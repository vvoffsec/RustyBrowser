/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Checks on what page processes tell the constellation, and page loads that move to another
//! process. This is a part of the constellation module, so that it can use its private fields.

use std::collections::hash_map::Entry;

use http::{HeaderMap, Method};
use layout_api::ScriptThreadFactory;
use log::{error, warn};
use net_traits::request::Referrer;
use net_traits::{CoreResourceThread, NetworkError, ResourceThreads};
use script_traits::{DiscardBrowsingContext, ScriptThreadMessage};
use servo_base::generic_channel::SendError;
use servo_base::id::{BrowsingContextId, PipelineId, ScriptEventLoopId};
use servo_constellation_traits::{
    LoadData, NavigationHistoryBehavior, ScriptToConstellationMessage,
    ServiceWorkerManagerFactory, TargetSnapshotParams,
};
use servo_url::{ImmutableOrigin, ServoUrl};

use super::{Constellation, NeedsToReload, SessionHistoryChange};
use crate::blob_tokens;
use crate::event_loop::EventLoop;
use crate::gate::{self, CrossSiteRedirect, GateMessage, RealChannels};
use crate::page_loads::{check_load, follow};
use crate::site::Site;

/// The same limit as for redirects within a site.
const MOST_REDIRECTS: u32 = 20;

/// The load of a frame that is on its way through the page around the frame.
pub(super) struct RelayedFrameLoad {
    /// What the page around the frame was told to load.
    shown_url: ServoUrl,
    load_data: LoadData,
    cross_site_redirects: u32,
}

impl<STF: ScriptThreadFactory, SWF: ServiceWorkerManagerFactory> Constellation<STF, SWF> {
    pub(crate) fn blob_token_channel(
        &mut self,
        is_private: bool,
    ) -> Result<CoreResourceThread, SendError> {
        let channel = &mut self.blob_token_channels[usize::from(is_private)];
        if let Some(channel) = channel {
            return Ok(channel.clone());
        }
        let resources = if is_private {
            &self.private_resource_threads
        } else {
            &self.public_resource_threads
        };
        Ok(channel
            .insert(blob_tokens::start(resources.core_thread.clone())?)
            .clone())
    }

    /// Channels for the service workers of a site, which check what they send.
    pub(super) fn service_worker_channels(
        &mut self,
        origin: &ImmutableOrigin,
    ) -> Result<ResourceThreads, SendError> {
        let real = RealChannels {
            blob_tokens: self.blob_token_channel(false)?,
            resources: self.public_resource_threads.clone(),
            storage: self.public_storage_threads.clone(),
            constellation: self.gate_sender.clone(),
        };
        let gated = gate::start(ScriptEventLoopId::new(), Site::for_origin(origin), real)?;
        Ok(gated.resources)
    }

    pub(super) fn handle_gate_message(&mut self, message: GateMessage) {
        match message {
            GateMessage::Script(event_loop_id, webview_id, pipeline_id, message) => {
                if let Err(reason) = self.check_page_message(event_loop_id, pipeline_id, &message) {
                    return error!("Refused {message:?} from a page process: {reason}");
                }
                // A page can only speak for the tab that it's in.
                let webview_id = self
                    .pipelines
                    .get(&pipeline_id)
                    .map_or(webview_id, |pipeline| pipeline.webview_id);
                self.handle_request_from_script((webview_id, pipeline_id, message));
            },
            GateMessage::Redirect(event_loop_id, redirect) => {
                self.handle_cross_site_redirect(event_loop_id, *redirect);
            },
        }
    }

    fn check_page_message(
        &self,
        event_loop_id: ScriptEventLoopId,
        source: PipelineId,
        message: &ScriptToConstellationMessage,
    ) -> Result<(), &'static str> {
        // A page that has closed can still send a message or two, which do nothing.
        let owns = |pipeline_id: PipelineId| {
            self.pipelines
                .get(&pipeline_id)
                .is_none_or(|pipeline| pipeline.event_loop.id() == event_loop_id)
        };
        let ensure = |allowed: bool, reason| allowed.then_some(()).ok_or(reason);
        const OTHER_PAGE: &str = "it's about a page in another process";
        const OTHER_SITE: &str = "it's about another site";

        // A page finds out which frames are around it by asking in the name of each of them.
        if matches!(
            message,
            ScriptToConstellationMessage::GetBrowsingContextInfo(..)
        ) {
            return Ok(());
        }
        ensure(owns(source), OTHER_PAGE)?;

        let event_loop = self
            .event_loops
            .iter()
            .filter_map(|event_loop| event_loop.upgrade())
            .find(|event_loop| event_loop.id() == event_loop_id);
        let no_site = Site::default();
        let site = event_loop.as_deref().map_or(&no_site, EventLoop::site);
        let check_load = |load_data: &LoadData| check_load(load_data, site, &owns);

        match message {
            ScriptToConstellationMessage::LoadUrl(load_data, ..) => {
                ensure(
                    load_data.url.as_str() != "about:srcdoc",
                    "only the page around a frame can load this",
                )?;
                check_load(load_data)
            },
            ScriptToConstellationMessage::ScriptLoadedURLInIFrame(load) => {
                let frame = &load.info;
                ensure(
                    owns(frame.parent_pipeline_id)
                        && self.is_frame_of(frame.browsing_context_id, frame.parent_pipeline_id),
                    OTHER_PAGE,
                )?;
                ensure(
                    !self.pipelines.contains_key(&frame.new_pipeline_id),
                    "the id for the new page is taken",
                )?;
                if self
                    .relayed_frame_loads
                    .get(&frame.browsing_context_id)
                    .is_some_and(|relayed| relayed.shown_url == load.load_data.url)
                {
                    // This is about to be replaced with the real load.
                    return Ok(());
                }
                check_load(&load.load_data)
            },
            ScriptToConstellationMessage::ScriptNewIFrame(load) => {
                let frame = &load.info;
                ensure(owns(frame.parent_pipeline_id), OTHER_PAGE)?;
                ensure(
                    !self.pipelines.contains_key(&frame.new_pipeline_id)
                        && !self
                            .browsing_contexts
                            .contains_key(&frame.browsing_context_id),
                    "the id for the new frame is taken",
                )?;
                check_load(&load.load_data)
            },
            ScriptToConstellationMessage::CreateAuxiliaryWebView(request) => {
                ensure(owns(request.opener_pipeline_id), OTHER_PAGE)?;
                check_load(&request.load_data)
            },
            ScriptToConstellationMessage::RemoveIFrame(frame, _) => ensure(
                self.browsing_contexts.get(frame).is_none_or(|frame| {
                    frame
                        .parent_pipeline_id
                        .is_some_and(|parent| self.pipelines.contains_key(&parent) && owns(parent))
                }),
                OTHER_PAGE,
            ),
            ScriptToConstellationMessage::IFrameSizes(sizes) => ensure(
                sizes.iter().all(|size| {
                    self.browsing_contexts
                        .get(&size.browsing_context_id)
                        .is_none_or(|frame| frame.parent_pipeline_id.is_some_and(owns))
                }),
                OTHER_PAGE,
            ),

            ScriptToConstellationMessage::PostMessage {
                source: sender,
                source_origin,
                ..
            } => {
                ensure(owns(*sender), OTHER_PAGE)?;
                ensure(site.may_act_as(source_origin), OTHER_SITE)
            },
            ScriptToConstellationMessage::NewBroadcastChannelRouter(_, _, origin)
            | ScriptToConstellationMessage::RemoveBroadcastChannelRouter(_, origin)
            | ScriptToConstellationMessage::NewBroadcastChannelNameInRouter(_, _, origin)
            | ScriptToConstellationMessage::RemoveBroadcastChannelNameInRouter(_, _, origin) => {
                ensure(site.may_act_as(origin), OTHER_SITE)
            },
            ScriptToConstellationMessage::ScheduleBroadcast(_, message) => {
                ensure(site.may_act_as(&message.origin), OTHER_SITE)
            },
            ScriptToConstellationMessage::BroadcastStorageEvent(_, url, ..)
            | ScriptToConstellationMessage::ForwardDOMMessage(_, url) => {
                ensure(site.may_use_data_of(url), OTHER_SITE)
            },

            ScriptToConstellationMessage::TraverseHistory(request) => ensure(
                self.pipelines
                    .get(&source)
                    .is_none_or(|pipeline| pipeline.webview_id == request.webview_id),
                OTHER_PAGE,
            ),

            // The address bar shows these.
            ScriptToConstellationMessage::SetFinalUrl(url)
            | ScriptToConstellationMessage::PushHistoryState(_, url)
            | ScriptToConstellationMessage::ReplaceHistoryState(_, url)
            | ScriptToConstellationMessage::NavigatedToFragment(url, _) => {
                ensure(site.may_show(url), OTHER_SITE)
            },
            ScriptToConstellationMessage::TitleChanged(pipeline_id, _)
            | ScriptToConstellationMessage::MediaSessionEvent(pipeline_id, _) => {
                ensure(owns(*pipeline_id), OTHER_PAGE)
            },
            ScriptToConstellationMessage::LogEntry(Some(reporter), ..) => {
                ensure(*reporter == event_loop_id, OTHER_PAGE)
            },

            // These are for pages that are part of the browser. The first one lists what is open
            // in other tabs.
            ScriptToConstellationMessage::ReportMemory(_)
            | ScriptToConstellationMessage::TriggerGarbageCollection => {
                Err("only the browser itself may send it")
            },
            _ => Ok(()),
        }
    }

    fn is_frame_of(&self, frame: BrowsingContextId, parent: PipelineId) -> bool {
        self.browsing_contexts
            .get(&frame)
            .is_none_or(|frame| frame.parent_pipeline_id == Some(parent))
    }

    /// Asks the page around a frame to load something else in it. That page can be from another
    /// site, so it doesn't get to see the full address, or anything else that the load holds.
    pub(super) fn relay_frame_load(
        &mut self,
        parent_pipeline_id: PipelineId,
        browsing_context_id: BrowsingContextId,
        load_data: LoadData,
        history_handling: NavigationHistoryBehavior,
        target_snapshot_params: TargetSnapshotParams,
        cross_site_redirects: u32,
    ) {
        let Some(parent) = self.pipelines.get(&parent_pipeline_id) else {
            return warn!("{parent_pipeline_id}: Child loaded after closure");
        };

        let mut shown = load_data.clone();
        if matches!(shown.url.scheme(), "http" | "https") {
            let url = shown.url.as_mut_url();
            url.set_path("");
            url.set_query(None);
            url.set_fragment(None);
            let _ = url.set_username("");
            let _ = url.set_password(None);
        }
        shown.method = Method::GET;
        shown.data = None;
        shown.headers = HeaderMap::new();
        shown.referrer = Referrer::NoReferrer;
        shown.js_eval_result = None;
        shown.srcdoc = String::new();

        self.relayed_frame_loads.insert(
            browsing_context_id,
            RelayedFrameLoad {
                shown_url: shown.url.clone(),
                load_data,
                cross_site_redirects,
            },
        );
        let result = parent.event_loop.send(ScriptThreadMessage::NavigateIframe(
            parent_pipeline_id,
            browsing_context_id,
            shown,
            history_handling,
            target_snapshot_params,
        ));
        if let Err(error) = result {
            self.handle_send_error(parent_pipeline_id, error);
        }
    }

    /// The other half of [`Self::relay_frame_load`]: puts the real load back. Returns how many
    /// redirects to another site it has had.
    pub(super) fn take_relayed_frame_load(
        &mut self,
        browsing_context_id: BrowsingContextId,
        load_data: &mut LoadData,
    ) -> u32 {
        match self.relayed_frame_loads.entry(browsing_context_id) {
            Entry::Occupied(relayed) if relayed.get().shown_url == load_data.url => {
                let relayed = relayed.remove();
                *load_data = relayed.load_data;
                relayed.cross_site_redirects
            },
            _ => 0,
        }
    }

    /// A page load was sent to another site. The process that started it may not have that site's
    /// page, so the load continues in one that may.
    fn handle_cross_site_redirect(
        &mut self,
        event_loop_id: ScriptEventLoopId,
        redirect: CrossSiteRedirect,
    ) {
        let pipeline_id = redirect.pipeline_id;
        let Some(pipeline) = self
            .pipelines
            .get(&pipeline_id)
            .filter(|pipeline| pipeline.event_loop.id() == event_loop_id)
        else {
            return error!("Refused a redirect from a page process: it's about another page");
        };
        let webview_id = pipeline.webview_id;
        let opener = pipeline.opener;
        let target_snapshot_params = pipeline.target_snapshot_params;
        let cross_site_redirects = pipeline.cross_site_redirects + 1;
        let mut load_data = pipeline.load_data.clone();

        let Some(change) = self.webviews.get(&webview_id).and_then(|webview| {
            webview
                .pending_changes
                .iter()
                .find(|change| change.new_pipeline_id == pipeline_id)
        }) else {
            return warn!("{pipeline_id}: Redirected, but isn't loading");
        };
        let browsing_context_id = change.browsing_context_id;
        let viewport_details = change.viewport_details;
        let replace = change.replace.clone();
        let new_browsing_context_info = change.new_browsing_context_info.clone();

        if cross_site_redirects > MOST_REDIRECTS {
            return redirect.finish(NetworkError::TooManyRedirects);
        }
        if let Err(error) = follow(&mut load_data, &redirect.answer, redirect.location.clone()) {
            return redirect.finish(error);
        }

        let browsing_context = self.browsing_contexts.get(&browsing_context_id);
        let parent_pipeline_id = browsing_context.map_or_else(
            || {
                new_browsing_context_info
                    .as_ref()
                    .and_then(|info| info.parent_pipeline_id)
            },
            |context| context.parent_pipeline_id,
        );
        let is_private = browsing_context.map_or_else(
            || {
                new_browsing_context_info
                    .as_ref()
                    .is_some_and(|info| info.is_private)
            },
            |context| context.is_private,
        );

        redirect.finish(NetworkError::LoadCancelled);

        if let Some(parent_pipeline_id) = parent_pipeline_id {
            // The old load closes when the new one starts.
            let history_handling = if matches!(replace, Some(NeedsToReload::No(_))) {
                NavigationHistoryBehavior::Replace
            } else {
                NavigationHistoryBehavior::Push
            };
            return self.relay_frame_load(
                parent_pipeline_id,
                browsing_context_id,
                load_data,
                history_handling,
                target_snapshot_params,
                cross_site_redirects,
            );
        }

        self.close_pipeline(pipeline_id, DiscardBrowsingContext::No);
        let new_pipeline_id = PipelineId::new();
        self.new_pipeline(
            new_pipeline_id,
            browsing_context_id,
            webview_id,
            None,
            opener,
            viewport_details,
            load_data,
            is_private,
            target_snapshot_params,
            None,
        );
        if let Some(pipeline) = self.pipelines.get_mut(&new_pipeline_id) {
            pipeline.cross_site_redirects = cross_site_redirects;
        }
        if let Some(webview) = self.webviews.get_mut(&webview_id) {
            webview.add_pending_change(SessionHistoryChange {
                webview_id,
                browsing_context_id,
                new_pipeline_id,
                replace,
                new_browsing_context_info,
                viewport_details,
            });
        }
    }
}
