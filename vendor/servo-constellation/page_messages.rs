/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Checks on what page processes tell the constellation, and page loads that move to another
//! process. This is a part of the constellation module, so that it can use its private fields.

use std::collections::{BTreeSet, HashSet};
use std::collections::hash_map::Entry;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use content_security_policy::sandboxing_directive::SandboxingFlagSet;
use crossbeam_channel::{Sender, unbounded};
use embedder_traits::{
    ContextMenuRequest, EmbedderControlId, EmbedderControlRequest, EmbedderControlResponse,
    EmbedderMsg, GeolocationError, GeolocationResult, JavaScriptEvaluationError, NewWebViewDetails,
    PipelineRect, SimpleDialogRequest, Theme,
};
use fonts::SystemFontServiceProxySender;
use http::{HeaderMap, Method};
use layout_api::ScriptThreadFactory;
use log::{error, warn};
use rustc_hash::FxHashMap;
use rustybrowser_media::calls::sockets::{self, Caller};
use net_traits::request::Referrer;
use net_traits::{CoreResourceThread, NetworkError, ReferrerPolicy, ResourceThreads};
use paint_api::CrossProcessPaintApi;
use script_traits::{
    DiscardBrowsingContext, DocumentActivity, NewPipelineInfo, ScriptThreadMessage,
};
use servo_base::generic_channel::{self, GenericCallback, GenericSender, SendError};
use servo_base::id::{
    BrowsingContextId, PipelineId, PipelineNamespaceId, PipelineNamespaceRequest,
    ScriptEventLoopId, WebViewId,
};
use servo_config::pref;
use servo_constellation_traits::calls::FromNetwork;
use servo_constellation_traits::{
    AuxiliaryWebViewCreationRequest, AuxiliaryWebViewCreationResponse, HistoryTraversalSource, IFrameLoadInfoWithData, LoadData, LoadOrigin, Login, LoginPlaces, LoginToFill, NavigationHistoryBehavior,
    CaptureError, Captured, DateRequest, Device, Icon, PasskeyAnswer, PasskeyRequest, Permission,
    ScriptToConstellationMessage, WebsiteNote,
    ServiceWorkerManagerFactory, TargetSnapshotParams,
};
use servo_url::{ImmutableOrigin, MutableOrigin, OriginSnapshot, ServoUrl};

use super::{Constellation, NeedsToReload, SessionHistoryChange, is_page_sandboxed};
use crate::FAILED;
use crate::blob_tokens;
use crate::browsingcontext::BrowsingContext;
use crate::captures;
use crate::constellation_webview::ConstellationWebView;
use crate::display_lists::can_exist;
use crate::embedder::ConstellationToEmbedderMsg;
use crate::embedder_messages::{self, Decision, MainPage, Pages, PersonInput};
use crate::event_loop::EventLoop;
use crate::font_messages;
use crate::gate::{self, CrossSiteRedirect, GateMessage, RealChannels, SendAnswer};
use crate::dates;
use crate::given_loads::GivenLoads;
use crate::icons;
use crate::spelling::Wrong;
use crate::logins::{self, Field, Sent};
use crate::passkeys;
use crate::permissions;
use crate::page_loads::{
    add_rules_around, check_load, check_origins, clean_load, is_from, keep_what_rules_ask_for,
};
use crate::ports::{self, Process};
use crate::pipeline::Pipeline;
use crate::posted_data;
use crate::questions::{self, Asker, Print};
use crate::site::{Site, is_blank_or_srcdoc, site_of_origin};

/// The same limit as for redirects within a site.
const MOST_REDIRECTS: u32 = 20;

/// How many frames can be inside each other. Some of the constellation's work calls itself for each.
const MOST_FRAMES_AROUND: usize = 100;

/// How many frames a tab can have, with those of the pages in its history. In Chrome, a page can have
/// 1,000.
const MOST_FRAMES: usize = 4000;

/// How many messages to the window can wait for the same page to be shown.
const MOST_EARLY_MESSAGES: usize = 100;

/// How much of a page's title is kept, in characters.
const LONGEST_TITLE: usize = 1000;

/// How many bytes an address can have that a page adds to the history without a new load. Some
/// pages keep what they show in it.
const LONGEST_HISTORY_ADDRESS: usize = 64 * 1024;

/// The load of a frame that is on its way through the page around the frame.
pub(super) struct RelayedFrameLoad {
    /// Goes to the page around the frame with the load, and comes back with its answer.
    ticket: PipelineId,
    /// None if another load has taken its place.
    load: Option<FrameLoad>,
}

/// What the page around a frame doesn't get to see or change.
#[derive(Clone)]
pub(super) struct FrameLoad {
    pub(super) load_data: LoadData,
    pub(super) target_snapshot_params: TargetSnapshotParams,
    pub(super) cross_site_redirects: u32,
    /// The entry of the history that the load brings back, if it does.
    pub(super) history_entry: Option<NeedsToReload>,
}

impl FrameLoad {
    pub(super) fn new(
        load_data: LoadData,
        target_snapshot_params: TargetSnapshotParams,
    ) -> Self {
        Self {
            load_data,
            target_snapshot_params,
            cross_site_redirects: 0,
            history_entry: None,
        }
    }
}

pub(super) type ServiceWorkerChannels = (
    ResourceThreads,
    CrossProcessPaintApi,
    SystemFontServiceProxySender,
);

/// A message to the window from a page that isn't shown yet.
pub(super) struct EarlyMessage {
    page: PipelineId,
    process: ScriptEventLoopId,
    message: EmbedderMsg,
    later: Sender<SendAnswer>,
}

/// The pages of one process.
struct PagesOf<'a, STF: ScriptThreadFactory, SWF: ServiceWorkerManagerFactory> {
    constellation: &'a Constellation<STF, SWF>,
    process: ScriptEventLoopId,
}

impl<STF: ScriptThreadFactory, SWF: ServiceWorkerManagerFactory> Pages for PagesOf<'_, STF, SWF> {
    fn tab_of(&self, page: PipelineId) -> Option<WebViewId> {
        self.constellation
            .pipelines
            .get(&page)
            .filter(|pipeline| pipeline.event_loop.id() == self.process)
            .map(|pipeline| pipeline.webview_id)
    }

    fn has_page_in(&self, tab: WebViewId) -> bool {
        self.constellation.pipelines.values().any(|pipeline| {
            pipeline.webview_id == tab && pipeline.event_loop.id() == self.process
        })
    }

    fn shows_page_in(&self, tab: WebViewId) -> bool {
        self.constellation
            .fully_active_browsing_contexts_iter(tab)
            .any(|context| self.tab_of(context.pipeline_id).is_some())
    }

    fn main_page_of(&self, page: PipelineId) -> Option<MainPage> {
        let tab = self.tab_of(page)?;
        let constellation = self.constellation;
        let (main_page, is_shown) = constellation.main_page_around(page)?;
        if is_shown {
            return Some(MainPage::Shown(main_page));
        }
        let changes = &constellation.webviews.get(&tab)?.pending_changes;
        changes
            .iter()
            .any(|change| change.new_pipeline_id == main_page)
            .then_some(MainPage::Loading(main_page))
    }

    fn main_page(&self, tab: WebViewId) -> Option<MainPage> {
        let browsing_context_id = BrowsingContextId::from(tab);
        let shown = self
            .constellation
            .browsing_contexts
            .get(&browsing_context_id)
            .map(|context| context.pipeline_id);
        if shown.is_some_and(|page| self.tab_of(page).is_some()) {
            return shown.map(MainPage::Shown);
        }
        self.constellation
            .webviews
            .get(&tab)?
            .pending_changes
            .iter()
            .filter(|change| change.browsing_context_id == browsing_context_id)
            .map(|change| change.new_pipeline_id)
            .find(|page| self.tab_of(*page).is_some())
            .map(MainPage::Loading)
    }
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
    ) -> Result<ServiceWorkerChannels, SendError> {
        let real = RealChannels {
            blob_tokens: self.blob_token_channel(false)?,
            claims: self.claims.clone(),
            pages: self.paint_rules.clone(),
            is_private: false,
            running: self.running_requests.clone(),
            waiting: self.waiting_requests.clone(),
            resources: self.public_resource_threads.clone(),
            storage: self.public_storage_threads.clone(),
            constellation: self.gate_sender.clone(),
            canvases: None,
        };
        let id = ScriptEventLoopId::new();
        // Service workers have no pages, so there's nothing that they may load or draw.
        let site = Site::for_origin(origin);
        let paint = self.paint_rules.start(id, &site, |_| ())?;
        let gated = gate::start(id, site, GivenLoads::default(), real)?;
        let fonts = self.system_font_service.to_sender();
        let fonts = font_messages::start(id, self.paint_rules.clone(), fonts)?;
        Ok((gated.resources, paint, fonts))
    }

    pub(super) fn handle_gate_message(&mut self, message: GateMessage) {
        match message {
            GateMessage::Script(event_loop_id, pipeline_id, mut message, copies) => {
                self.complete_load(event_loop_id, pipeline_id, &mut message);
                let checked = self
                    .check_page_message(event_loop_id, pipeline_id, &message)
                    .and_then(|()| self.check_ports(event_loop_id, &mut message));
                if let Err(reason) = checked {
                    let name: &'static str = (&message).into();
                    error!("Refused {name} from a page process: {reason}");
                    return refuse(message);
                }
                let message = self.copy_message(event_loop_id, pipeline_id, message, &copies);
                let Some(message) = message else { return };
                // A page can only speak for the tab that it's in, and one that has closed for none.
                let webview_id = self
                    .pipelines
                    .get(&pipeline_id)
                    .map_or(self.closed_tab, |pipeline| pipeline.webview_id);
                let shows_page =
                    matches!(message, ScriptToConstellationMessage::ActivateDocument);
                self.handle_request_from_script((webview_id, pipeline_id, message));
                if shows_page {
                    self.pass_on_early_messages();
                }
            },
            GateMessage::Redirect(event_loop_id, redirect) => {
                self.handle_cross_site_redirect(event_loop_id, *redirect);
            },
            GateMessage::Moved(event_loop_id, pipeline_id, load_data) => {
                if let Some(pipeline) = self
                    .pipelines
                    .get_mut(&pipeline_id)
                    .filter(|pipeline| pipeline.event_loop.id() == event_loop_id)
                {
                    pipeline.url = load_data.url.clone();
                    pipeline.load_data = *load_data;
                }
            },
            GateMessage::Namespace(event_loop_id, PipelineNamespaceRequest(sender), later) => {
                let id = self.new_namespace_for(event_loop_id);
                let _ = later.send(Box::new(move || {
                    let _ = sender.send(id);
                }));
            },
            GateMessage::Done(done) => drop(done),
            GateMessage::Embedder(event_loop_id, message, later) => {
                self.handle_embedder_message(event_loop_id, message, later);
            },
            GateMessage::PickFiles(event_loop_id, id, go_on) => {
                let may = self.check_input(event_loop_id, |pages, input, now| {
                    embedder_messages::may_pick_files(event_loop_id, &id, pages, input, now)
                });
                match &may {
                    // The window doesn't hear of files that it gave itself.
                    Ok(dropped) if dropped.is_empty() => self.note_asker(id),
                    Ok(_) => {},
                    Err(reason) => {
                        warn!("A page process may not let the person pick files: {reason}");
                    },
                }
                go_on(may.ok());
            },
        }
    }

    /// Has a message for several pages sent, or gives any other message back. Only the site itself
    /// should wait until every page has its copy.
    fn copy_message(
        &mut self,
        process: ScriptEventLoopId,
        page: PipelineId,
        message: ScriptToConstellationMessage,
        copies: &Sender<SendAnswer>,
    ) -> Option<ScriptToConstellationMessage> {
        let send = match message {
            ScriptToConstellationMessage::ScheduleBroadcast(router, mut message) => {
                let size = message.channel_name.len()
                    + posted_data::heap_size(&mut message.data)
                    + posted_data::shared_size(&message.data);
                let (receivers, send) = self.broadcast(page, router, message);
                self.port_rules.copy(process, size, receivers, send)
            },
            ScriptToConstellationMessage::BroadcastStorageEvent(storage, url, key, old, new) => {
                let texts = [&key, &old, &new].into_iter().flatten();
                let size = url.as_str().len() + texts.map(String::len).sum::<usize>();
                let (receivers, send) = self.storage_event(page, storage, url, key, old, new);
                self.port_rules.copy(process, size, receivers, send)
            },
            message => return Some(message),
        };
        match send {
            Ok(send) => {
                let _ = copies.send(send);
            },
            Err(reason) => error!("Refused a message from a page process: {reason}"),
        }
        None
    }

    /// Generates a new namespace for ids that a page process makes.
    pub(crate) fn new_namespace_for(&mut self, process: ScriptEventLoopId) -> PipelineNamespaceId {
        let id = self.next_pipeline_namespace_id();
        self.port_rules.add_namespace(id, process);
        self.paint_rules.add_namespace(id, process);
        self.claims.add_namespace(id, process);
        id
    }

    /// Checks something that depends on what the person did in the pages of a process.
    fn check_input<T>(
        &mut self,
        process: ScriptEventLoopId,
        check: impl FnOnce(&PagesOf<'_, STF, SWF>, &mut PersonInput, Instant) -> T,
    ) -> T {
        // Taken out because the check also needs the rest of the constellation.
        let mut input = std::mem::take(&mut self.person_input);
        let pages = PagesOf {
            constellation: self,
            process,
        };
        let result = check(&pages, &mut input, Instant::now());
        self.person_input = input;
        result
    }

    /// The main page around a page, or that page itself, and whether the tab shows it. None if a
    /// frame on the way there shows something else by now.
    fn main_page_around(&self, mut page: PipelineId) -> Option<(PipelineId, bool)> {
        loop {
            let frame = self.pipelines.get(&page)?.browsing_context_id;
            // The first page of a new tab is in none yet.
            let context = self.browsing_contexts.get(&frame);
            let is_shown = context.is_some_and(|context| context.pipeline_id == page);
            match context.and_then(|context| context.parent_pipeline_id) {
                Some(parent) if is_shown => page = parent,
                Some(_) => return None,
                None => return Some((page, is_shown)),
            }
        }
    }

    /// Whether the page that starts this load belongs to another site than the main page that the tab
    /// shows.
    pub(crate) fn is_foreign(&self, new: &NewPipelineInfo) -> bool {
        let LoadOrigin::Script(origin) = &new.load_data.load_origin else {
            return false;
        };
        let main_page = match new.parent_info {
            Some(parent) => self.main_page_around(parent).map(|(page, _)| page),
            None => (self.browsing_contexts.get(&new.browsing_context_id))
                .map(|context| context.pipeline_id),
        };
        let main_page = main_page.and_then(|page| self.pipelines.get(&page));
        let site = site_of_origin(origin.immutable());
        main_page.is_none_or(|page| page.event_loop.site().data() != site.as_ref())
    }

    /// Tells the window who asks, before the question arrives there.
    fn note_asker(&mut self, id: EmbedderControlId) {
        let press = self.person_input.take_menu_place();
        let wrong = self.wrong_word.take();
        if let Some((asker, _)) = self.asker(id.pipeline_id) {
            questions::ask(
                id,
                Asker {
                    press,
                    wrong,
                    ..asker
                },
            );
        }
    }

    /// The menu is checked like any other.
    pub(super) fn handle_show_word_menu(
        &mut self,
        page: PipelineId,
        (id, place, menu): (EmbedderControlId, PipelineRect, ContextMenuRequest),
        wrong: Wrong,
    ) {
        let Some(process) = self.pipelines.get(&page).map(|page| page.event_loop.id()) else {
            return;
        };
        self.wrong_word = wrong.word.is_fine().then_some(wrong);
        let menu = EmbedderControlRequest::ContextMenu(menu);
        let message = EmbedderMsg::ShowEmbedderControl(id, place, menu);
        // Nobody waits for the answer to a menu.
        let (nobody, _) = unbounded();
        self.handle_embedder_message(process, message, nobody);
        self.wrong_word = None;
    }

    /// A page wants to be printed.
    pub(super) fn print(&mut self, page: PipelineId) {
        let flags = self.sandboxing_flags(page);
        if flags.contains(SandboxingFlagSet::SANDBOXED_MODALS_FLAG) {
            return;
        }
        let Some((asker, true)) = self.asker(page) else {
            return;
        };
        let Some(source) = self.pipelines.get(&page) else {
            return;
        };
        let (tab, process) = (source.webview_id, source.event_loop.id());
        let input = &mut self.person_input;
        let print = match input.judge_print(process, tab, page, Instant::now()) {
            print if page == asker.main_page => print,
            Print::Now => Print::Part,
            _ => return,
        };
        questions::print(tab, print, asker);
    }

    /// Whose question it is, and whether the tab shows that page.
    fn asker(&self, id: PipelineId) -> Option<(Asker, bool)> {
        let (main_page, is_shown) = self.main_page_around(id)?;
        let page = self.pipelines.get(&id)?;
        let address = if id == main_page {
            // As in the address bar.
            Some(page.url.clone())
        } else {
            let origin = origin_of_page(page);
            let address = origin.is_tuple().then(|| origin.ascii_serialization());
            address.and_then(|address| ServoUrl::parse(&address).ok())
        };
        let asker = Asker {
            main_page,
            address,
            press: None,
            wrong: None,
        };
        Some((asker, is_shown))
    }

    /// Has to be called before the window hears of a new page in the tab.
    pub(super) fn note_shown_page(&mut self, tab: WebViewId) {
        let shown = self.browsing_contexts.get(&BrowsingContextId::from(tab));
        let last = questions::show(tab, shown.map(|context| context.pipeline_id));
        if let Some(last) = last {
            permissions::forget_page(last);
        }
        if let Some(last) = last.and_then(|last| self.pipelines.get(&last)) {
            self.person_input.left(last.event_loop.id());
        }
    }

    fn handle_embedder_message(
        &mut self,
        process: ScriptEventLoopId,
        mut message: EmbedderMsg,
        later: Sender<SendAnswer>,
    ) {
        let decision = self.check_input(process, |pages, input, now| {
            embedder_messages::check(process, &mut message, pages, input, now)
        });

        let reason = match decision {
            Ok(Decision::Pass) => {
                match &message {
                    EmbedderMsg::ShowEmbedderControl(id, ..)
                    | EmbedderMsg::ShowSimpleDialog(
                        _,
                        SimpleDialogRequest::Alert { id, .. }
                        | SimpleDialogRequest::Confirm { id, .. }
                        | SimpleDialogRequest::Prompt { id, .. },
                    ) => self.note_asker(*id),
                    EmbedderMsg::NotifyFullscreenStateChanged(tab, is_full) => {
                        questions::fill(*tab, *is_full);
                    },
                    _ => {}
                }
                return self.embedder_proxy.send(message);
            }
            Ok(Decision::WaitFor(page)) => {
                let waiting = self.early_messages.iter().filter(|early| early.page == page);
                if waiting.count() < MOST_EARLY_MESSAGES {
                    return self.early_messages.push(EarlyMessage {
                        page,
                        process,
                        message,
                        later,
                    });
                }
                "too many messages wait for the page to be shown"
            },
            Err(reason) => reason,
        };
        let name: &'static str = (&message).into();
        warn!("Refused {name} from a page process: {reason}");
        // A menu that doesn't open closes again with the same choice.
        if let EmbedderMsg::ShowEmbedderControl(
            id,
            _,
            EmbedderControlRequest::SelectElement(menu),
        ) = message
        {
            let choice = EmbedderControlResponse::SelectElement(menu.selected_options);
            let answer = ScriptThreadMessage::EmbedderControlResponse(id, choice);
            if let Some(page) = self.event_loop(process) {
                let _ = page.send(answer);
            }
            return;
        }
        let _ = later.send(Box::new(|| embedder_messages::refuse(message)));
    }

    /// Checks the messages to the window again that were waiting for a page to be shown.
    fn pass_on_early_messages(&mut self) {
        for early in std::mem::take(&mut self.early_messages) {
            self.handle_embedder_message(early.process, early.message, early.later);
        }
    }

    pub(super) fn forget_ended_processes(&mut self) {
        let running: HashSet<_> = self
            .event_loops
            .iter()
            .filter_map(|event_loop| event_loop.upgrade())
            .map(|event_loop| event_loop.id())
            .collect();
        let gone = self.port_rules.keep_only(&running);
        for router in gone.routers {
            self.handle_remove_messageport_router(router);
        }
        for port in gone.ports {
            self.remove_port(port);
        }
        for router in gone.broadcast_routers {
            self.broadcast_channels
                .remove_broadcast_channel_router(router);
        }
        self.paint_rules.keep_only(&running);
        self.claims.keep_only(&running);
        self.person_input.keep_only(&running);
        self.early_messages
            .retain(|early| running.contains(&early.process));
        let unanswered: Vec<_> = self
            .evaluations
            .iter()
            .filter(|(_, process)| !running.contains(process))
            .map(|(id, _)| *id)
            .collect();
        for id in unanswered {
            self.handle_finish_javascript_evaluation(
                id,
                Err(JavaScriptEvaluationError::InternalError),
            );
        }
    }

    fn event_loop(&self, id: ScriptEventLoopId) -> Option<Rc<EventLoop>> {
        self.event_loops
            .iter()
            .filter_map(|event_loop| event_loop.upgrade())
            .find(|event_loop| event_loop.id() == id)
    }

    /// The process that gets a message to the page in `target`, if that page can be from the
    /// origin that the message is for.
    pub(super) fn process_for_message(
        &self,
        from: ScriptEventLoopId,
        target: BrowsingContextId,
        target_origin: Option<&ImmutableOrigin>,
    ) -> Option<Process> {
        let page = self.browsing_contexts.get(&target)?.pipeline_id;
        let event_loop = &self.pipelines.get(&page)?.event_loop;
        target_origin
            .is_none_or(|origin| {
                if origin.is_tuple() {
                    event_loop.site().may_act_as(origin)
                } else {
                    // Pages can only name their own origin of this kind, and no other process has it.
                    event_loop.id() == from
                }
            })
            .then(|| process(event_loop))
    }

    /// Opens another tab for a page, if the person has just pressed something in it. Everybody waits
    /// for the thread of the window here, so this happens at most once for each press.
    pub(super) fn open_tab_for_page(&mut self, request: AuxiliaryWebViewCreationRequest) {
        let AuxiliaryWebViewCreationRequest {
            mut load_data,
            opener_webview_id,
            opener_pipeline_id,
            noopener,
            response_sender,
        } = request;
        load_data.sandbox_of_tab = load_data.creation_sandboxing_flag_set;
        let refuse = |reason| {
            warn!("No new tab for a page: {reason}");
            let _ = response_sender.send(None);
        };
        let Some(opener) = self.pipelines.get(&opener_pipeline_id) else {
            return refuse("it has closed");
        };
        let (event_loop, opener_frame) = (opener.event_loop.clone(), opener.browsing_context_id);
        // Not that of its tab, because the person may be on the way to another website there.
        let mut group = opener.group.clone();
        if noopener {
            // The tabs know nothing of each other, so the next page gets a process of its own.
            group = Default::default();
        }
        let Some(frame) = self.browsing_contexts.get(&opener_frame) else {
            return refuse("its frame has closed");
        };
        let (is_private, is_secure, upgrades) = (
            frame.is_private,
            frame.inherited_secure_context,
            frame.upgrade_insecure_navigations_set.clone(),
        );
        if !self.person_input.take_press(event_loop.id(), Instant::now()) {
            return refuse("nobody has pressed anything in it");
        }
        let Some((sender, answer)) = generic_channel::channel() else {
            return refuse("there is no channel left");
        };
        let ask = ConstellationToEmbedderMsg::AllowOpeningWebView(opener_webview_id, sender);
        self.constellation_to_embedder_proxy.send(ask);
        let Ok(Some(NewWebViewDetails {
            webview_id,
            viewport_details,
            user_content_manager_id,
        })) = answer.recv()
        else {
            return refuse("the window doesn't want one");
        };

        // From here on as in Servo.
        let event_loop_id = event_loop.id();
        let browsing_context_id = BrowsingContextId::from(webview_id);
        let pipeline_id = PipelineId::new();
        self.paint_rules
            .page_opened(pipeline_id, event_loop.id(), webview_id, None);
        let pipeline = Pipeline::new_already_spawned(
            pipeline_id,
            browsing_context_id,
            webview_id,
            (!noopener).then_some(opener_frame),
            group.clone(),
            event_loop,
            self.paint_proxy.clone(),
            false,
            load_data,
        );
        if !noopener {
            self.claims
                .tab_opened(event_loop_id, opener_webview_id, webview_id);
        }
        self.pipelines.insert(pipeline_id, pipeline);
        let mut webview = ConstellationWebView::new(
            webview_id,
            group,
            browsing_context_id,
            user_content_manager_id,
        );
        // The page has taken it over too.
        let theme = self.webviews.get(&opener_webview_id);
        webview.set_theme(theme.map_or(Theme::Light, |opener| opener.theme()));
        self.webviews.insert(webview_id, webview);
        self.new_browsing_context(
            browsing_context_id,
            webview_id,
            pipeline_id,
            None,
            viewport_details,
            is_private,
            is_secure,
            upgrades,
        );
        self.set_frame_tree_for_webview(webview_id);
        self.note_shown_page(webview_id);
        let _ = response_sender.send(Some(AuxiliaryWebViewCreationResponse {
            new_webview_id: webview_id,
            new_pipeline_id: pipeline_id,
            user_content_manager_id,
        }));
    }

    fn check_ports(
        &mut self,
        from: ScriptEventLoopId,
        message: &mut ScriptToConstellationMessage,
    ) -> Result<(), &'static str> {
        // A process without pages is about to end, and has no ports any more.
        let from = self
            .event_loop(from)
            .as_deref()
            .map(process)
            .unwrap_or_else(|| Process {
                id: from,
                site: Site::default(),
            });
        let to = match message {
            ScriptToConstellationMessage::PostMessage {
                target,
                target_origin,
                ..
            } => self.process_for_message(from.id, *target, target_origin.as_ref()),
            _ => None,
        };
        self.port_rules.check(&from, to.as_ref(), message)
    }

    /// The sandbox flags of a page, as far as the browser knows. The rules of the page itself can
    /// add more, and an honest process says so.
    pub(super) fn sandboxing_flags(&self, page: PipelineId) -> SandboxingFlagSet {
        self.pipelines
            .get(&page)
            .map(|pipeline| pipeline.load_data.creation_sandboxing_flag_set)
            .unwrap_or_default()
    }

    /// Whether this page is in a sandbox that keeps it from saving files. If it's gone, nobody knows.
    fn saves_no_files(&self, page: PipelineId) -> bool {
        self.pipelines.get(&page).is_none_or(|page| {
            let from_server = page.event_loop.given_loads().sandbox_from_server(page.id);
            (page.load_data.creation_sandboxing_flag_set | from_server)
                .contains(SandboxingFlagSet::SANDBOXED_DOWNLOADS_BROWSING_CONTEXT_FLAG)
        })
    }

    /// Corrects a load that a page starts with what the browser knows, before it's checked.
    fn complete_load(
        &mut self,
        process: ScriptEventLoopId,
        source: PipelineId,
        message: &mut ScriptToConstellationMessage,
    ) {
        let (load_data, flags, around, is_frame) = match message {
            // The source is the page that is replaced.
            ScriptToConstellationMessage::LoadUrl(load_data, _, params) => {
                params.sandboxing_flags |= self.flags_for_next_page(source);
                let page = self.pipelines.get(&source);
                let is_frame =
                    page.is_some_and(|page| page.browsing_context_id != page.webview_id);
                load_data.sandbox_of_tab = page
                    .map(|page| page.load_data.sandbox_of_tab)
                    .unwrap_or_default();
                // The page has added its own rules to these since, and will do that again.
                if load_data.reload_navigation
                    && matches!(load_data.url.scheme(), "blob" | "data")
                    && let Some(page) = page
                {
                    load_data.policy_container = page.load_data.policy_container.clone();
                    load_data.blob_policy = page.load_data.blob_policy.clone();
                }
                (load_data, params.sandboxing_flags, None, is_frame)
            },
            ScriptToConstellationMessage::ScriptLoadedURLInIFrame(load) |
            ScriptToConstellationMessage::ScriptNewIFrame(load) => {
                if self.find_relayed_frame_load(load).is_some() {
                    // This is about to be replaced with the real load.
                    return;
                }
                let flags = &mut load.info.target_snapshot_params.sandboxing_flags;
                let around = load.info.parent_pipeline_id;
                *flags |= self.sandboxing_flags(around);
                (&mut load.load_data, *flags, Some(around), true)
            },
            _ => return,
        };
        load_data.creation_sandboxing_flag_set = flags;
        // The page around a frame doesn't say that it's the one. Only a hacked process leaves out who
        // starts another load.
        let starter = load_data.creator_pipeline_id.or(around);
        load_data.starter_saves_no_files = starter.is_none_or(|page| self.saves_no_files(page));

        let event_loop = self.event_loop(process);
        let no_site = Site::default();
        let site = event_loop.as_deref().map_or(&no_site, EventLoop::site);
        let person_input = &mut self.person_input;
        let is_chosen = || {
            let now = Instant::now();
            // Frames get no saved sign-ins, so they leave the choice for a page.
            if is_frame {
                person_input.has_chosen(process, now)
            } else {
                person_input.take_choice(process, now)
            }
        };
        clean_load(load_data, site, is_chosen, |page| {
            self.pipelines.contains_key(&page)
        });
    }

    /// The sandbox flags that the page which comes after `page` in the same place has at least.
    fn flags_for_next_page(&self, page: PipelineId) -> SandboxingFlagSet {
        let Some(pipeline) = self.pipelines.get(&page) else {
            return SandboxingFlagSet::empty();
        };
        let parent = self
            .browsing_contexts
            .get(&pipeline.browsing_context_id)
            .and_then(|context| context.parent_pipeline_id)
            .and_then(|parent| self.pipelines.get(&parent));
        match parent {
            // This process has the element of the frame, and can have changed its flags.
            Some(parent) if parent.event_loop.id() == pipeline.event_loop.id() => {
                self.sandboxing_flags(parent.id)
            },
            Some(parent) => self.sandboxing_flags(parent.id) | self.sandboxing_flags(page),
            // A tab doesn't keep the flags of its last page, only those that it was opened with. An
            // address that the person enters has none, but the pages before it still do.
            None if pipeline.browsing_context_id == pipeline.webview_id => {
                pipeline.load_data.sandbox_of_tab
            },
            None => self.sandboxing_flags(page),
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
        const OTHER_ORIGIN: &str = "it's an address that the page didn't come from";
        const OTHER_TAB: &str = "it's about a page in a tab that it has nothing to do with";
        const NOT_USED: &str = "this is turned off";
        const NO_SIZE: &str = "a frame can't have this size";
        const NOT_EMPTY: &str = "new frames start with an empty page";

        let can_see_page = |page: &PipelineId| self.can_see_page(event_loop_id, *page);
        let can_see_frame = |frame: &BrowsingContextId| {
            self.browsing_contexts
                .get(frame)
                .is_none_or(|frame| self.can_see_page(event_loop_id, frame.pipeline_id))
        };

        // A page finds out which frames are around it by asking in the name of each of them.
        if let ScriptToConstellationMessage::GetBrowsingContextInfo(page, _) = message {
            return ensure(can_see_page(page), OTHER_TAB);
        }
        ensure(owns(source), OTHER_PAGE)?;
        // None if the page has closed.
        let page = self.pipelines.get(&source);
        let page_around = page
            .and_then(|page| self.browsing_contexts.get(&page.browsing_context_id))
            .and_then(|frame| frame.parent_pipeline_id);
        let is_tab_of = |page: PipelineId, tab: WebViewId| {
            self.pipelines
                .get(&page)
                .is_none_or(|page| page.webview_id == tab)
        };

        // A page that is only in the history, or inside one that is, leaves the others alone. Honest
        // ones stand still there, but can have sent something just before they were left.
        let acts = match message {
            ScriptToConstellationMessage::LoadUrl(..)
            | ScriptToConstellationMessage::TraverseHistory(_)
            | ScriptToConstellationMessage::PushHistoryState(..)
            | ScriptToConstellationMessage::ReplaceHistoryState(..)
            | ScriptToConstellationMessage::NavigatedToFragment(..)
            | ScriptToConstellationMessage::FocusRemoteBrowsingContext(..)
            | ScriptToConstellationMessage::ForwardKeyboardScroll(..)
            | ScriptToConstellationMessage::LoginField(..)
            | ScriptToConstellationMessage::LoginSent(_)
            | ScriptToConstellationMessage::AskForPasskey(..)
            | ScriptToConstellationMessage::AskForPermission(..)
            | ScriptToConstellationMessage::Capture(..)
            | ScriptToConstellationMessage::OpenCall(_)
            | ScriptToConstellationMessage::GetPosition(..)
            | ScriptToConstellationMessage::TellPerson(_)
            | ScriptToConstellationMessage::ShowWordMenu(..)
            | ScriptToConstellationMessage::AskForDate(..) => Some(source),
            ScriptToConstellationMessage::PostMessage { source, .. } => Some(*source),
            _ => None,
        };
        ensure(
            acts.is_none_or(|page| self.get_activity(page) == DocumentActivity::FullyActive),
            "its page isn't shown any more",
        )?;

        let event_loop = self.event_loop(event_loop_id);
        let no_site = Site::default();
        let site = event_loop.as_deref().map_or(&no_site, EventLoop::site);
        // The new page can end up in the process of the one that made it, so that one has to exist.
        let is_in_process = |page: PipelineId| self.pipelines.contains_key(&page) && owns(page);
        let check_load = |load_data: &LoadData| {
            check_load(load_data, site, &is_in_process)?;
            let is_one = |is_it: &dyn Fn(&Pipeline) -> bool| {
                let mut pages = self.pipelines.values();
                pages.any(|page| page.event_loop.id() == event_loop_id && is_it(page))
            };
            check_origins(
                load_data,
                |origin| is_one(&|page| origin_of_page(page) == *origin),
                |origin| is_one(&|page| origin_of_source(page) == *origin),
            )
        };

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
                    is_tab_of(frame.parent_pipeline_id, frame.webview_id),
                    OTHER_TAB,
                )?;
                ensure(
                    !self.pipelines.contains_key(&frame.new_pipeline_id),
                    "the id for the new page is taken",
                )?;
                ensure(can_exist(&load.viewport_details), NO_SIZE)?;
                if self.find_relayed_frame_load(load).is_some() {
                    // This is about to be replaced with the real load.
                    return Ok(());
                }
                check_load(&load.load_data)
            },
            ScriptToConstellationMessage::ScriptNewIFrame(load) => {
                let frame = &load.info;
                ensure(owns(frame.parent_pipeline_id), OTHER_PAGE)?;
                ensure(
                    is_tab_of(frame.parent_pipeline_id, frame.webview_id),
                    OTHER_TAB,
                )?;
                ensure(can_exist(&load.viewport_details), NO_SIZE)?;
                ensure(starts_empty(&load.load_data), NOT_EMPTY)?;
                ensure(
                    !self.pipelines.contains_key(&frame.new_pipeline_id)
                        && !self
                            .browsing_contexts
                            .contains_key(&frame.browsing_context_id),
                    "the id for the new frame is taken",
                )?;
                ensure(
                    self.pages_around(frame.parent_pipeline_id).count() < MOST_FRAMES_AROUND,
                    "too many frames are inside each other",
                )?;
                let in_tab = |other: &&BrowsingContext| other.webview_id == frame.webview_id;
                ensure(
                    self.browsing_contexts.values().filter(in_tab).count() <= MOST_FRAMES,
                    "the tab has too many frames",
                )?;
                check_load(&load.load_data)
            },
            ScriptToConstellationMessage::CreateAuxiliaryWebView(request) => {
                let opener = request.opener_pipeline_id;
                ensure(owns(opener) && self.pipelines.contains_key(&opener), OTHER_PAGE)?;
                ensure(is_tab_of(opener, request.opener_webview_id), OTHER_TAB)?;
                ensure(
                    self.get_activity(opener) == DocumentActivity::FullyActive,
                    "its page isn't shown any more",
                )?;
                // This is about frames. The rules of a page itself come with the load, for the tab.
                let kept_in = SandboxingFlagSet::SANDBOXED_AUXILIARY_NAVIGATION_BROWSING_CONTEXT_FLAG
                    | SandboxingFlagSet::SANDBOX_PROPOGATES_TO_AUXILIARY_BROWSING_CONTEXTS_FLAG;
                ensure(
                    !self.sandboxing_flags(opener).intersects(kept_in),
                    "a page in a sandbox can't open tabs outside of it",
                )?;
                ensure(starts_empty(&request.load_data), NOT_EMPTY)?;
                check_load(&request.load_data)
            },
            ScriptToConstellationMessage::RemoveIFrame(frame, _) => ensure(
                self.browsing_contexts.get(frame).is_none_or(|frame| {
                    page.is_some_and(|page| page.webview_id == frame.webview_id)
                        && frame.parent_pipeline_id.is_some_and(|parent| {
                            self.pipelines.contains_key(&parent) && owns(parent)
                        })
                }),
                OTHER_PAGE,
            ),
            ScriptToConstellationMessage::IFrameSizes(sizes) => {
                let is_own = |frame| {
                    self.browsing_contexts
                        .get(frame)
                        .is_none_or(|frame| frame.parent_pipeline_id.is_some_and(owns))
                };
                ensure(
                    sizes.iter().all(|size| is_own(&size.browsing_context_id)),
                    OTHER_PAGE,
                )?;
                ensure(sizes.iter().all(|size| can_exist(&size.size)), NO_SIZE)
            },

            ScriptToConstellationMessage::PostMessage {
                source: sender,
                source_origin,
                target,
                ..
            } => {
                ensure(owns(*sender), OTHER_PAGE)?;
                ensure(can_see_frame(target), OTHER_TAB)?;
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
            ScriptToConstellationMessage::BroadcastStorageEvent(_, url, ..) => {
                ensure(site.may_use_data_of(url), OTHER_SITE)
            },

            ScriptToConstellationMessage::TraverseHistory(request) => ensure(
                page.is_some_and(|page| page.webview_id == request.webview_id)
                    && matches!(request.source, HistoryTraversalSource::Script),
                OTHER_TAB,
            ),
            ScriptToConstellationMessage::DiscardTopLevelBrowsingContext => ensure(
                page.and_then(|page| self.browsing_contexts.get(&page.webview_id.into()))
                    .is_some_and(|shown| shown.pipeline_id == source),
                "only the main page of a tab can close it",
            ),
            // It may not be shown yet.
            ScriptToConstellationMessage::DisownOpener => ensure(
                page.is_none_or(|page| page.browsing_context_id == page.webview_id),
                "only the main page of a tab can let go of its opener",
            ),

            ScriptToConstellationMessage::GetTopForBrowsingContext(frame, _)
            | ScriptToConstellationMessage::GetChildBrowsingContextCount(frame, _)
            | ScriptToConstellationMessage::GetChildBrowsingContextId(frame, ..)
            | ScriptToConstellationMessage::FocusRemoteBrowsingContext(frame, _) => {
                ensure(can_see_frame(frame), OTHER_TAB)
            },
            ScriptToConstellationMessage::GetDocumentOriginDetails(page, _) => {
                let is_around = || {
                    let mut own = self.pipelines.values();
                    own.any(|own| {
                        own.event_loop.id() == event_loop_id && self.is_at_or_around(*page, own.id)
                    })
                };
                ensure(
                    !self.pipelines.contains_key(page) || is_around(),
                    "it isn't about a page around one of its own",
                )
            },
            ScriptToConstellationMessage::IsCurrentlyFullyActive(page, _) => {
                ensure(can_see_page(page), OTHER_TAB)
            },
            ScriptToConstellationMessage::FocusAncestorBrowsingContextsForFocusingSteps(
                Some(frame),
                _,
            ) => ensure(self.is_frame_of(*frame, source), OTHER_PAGE),
            ScriptToConstellationMessage::ForwardKeyboardScroll(target, _) => {
                ensure(page_around == Some(*target), OTHER_PAGE)
            },
            // Nothing in Servo sends it.
            ScriptToConstellationMessage::GetDocumentOrigin(..) => Err(NOT_USED),

            // The address bar shows these.
            ScriptToConstellationMessage::SetFinalUrl(url) => {
                ensure(site.may_show(url), OTHER_SITE)?;
                ensure(page.is_none_or(|page| may_be_at(page, url)), OTHER_ORIGIN)
            },
            ScriptToConstellationMessage::PushHistoryState(_, url)
            | ScriptToConstellationMessage::ReplaceHistoryState(_, url)
            | ScriptToConstellationMessage::NavigatedToFragment(url, _) => {
                ensure(site.may_show(url), OTHER_SITE)?;
                ensure(page.is_none_or(|page| may_be_at(page, url)), OTHER_ORIGIN)?;
                // A page that was loaded from a longer address can keep that.
                ensure(
                    url.as_str().len() <= LONGEST_HISTORY_ADDRESS
                        || page.is_some_and(|page| page.url == *url),
                    "the address is too long for the history",
                )
            },
            ScriptToConstellationMessage::LoginSent(login) => {
                ensure(logins::can_be_sent(login), "nobody has such a login")
            },
            ScriptToConstellationMessage::AskForPasskey(request, _) => {
                ensure(request.fits(), "no website asks for such a passkey")
            },
            ScriptToConstellationMessage::TellPerson(note) => {
                ensure(note.fits(), "no notification is that long")
            },
            ScriptToConstellationMessage::AskForPermission(permissions, _) => {
                let together = [Permission::Camera, Permission::Microphone].into();
                ensure(
                    permissions.len() == 1 || *permissions == together,
                    "these can't be asked for together",
                )
            },
            ScriptToConstellationMessage::AskForDate(request, _) => {
                ensure(request.fits(), "no field has such a date")
            },
            ScriptToConstellationMessage::TitleChanged(pipeline_id, _) => {
                ensure(owns(*pipeline_id), OTHER_PAGE)
            },
            ScriptToConstellationMessage::IconChanged(pipeline_id, icon) => {
                ensure(owns(*pipeline_id), OTHER_PAGE)?;
                ensure(icon.fits(), "all icons have the same size")
            },
            ScriptToConstellationMessage::MediaSessionEvent(pipeline_id, _) => {
                ensure(page.is_some() && *pipeline_id == source, OTHER_PAGE)
            },
            ScriptToConstellationMessage::FinishJavaScriptEvaluation(id, _) => ensure(
                self.evaluations.get(id) == Some(&event_loop_id)
                    || self.searches.waits_for(*id, source),
                "nobody asked the process to run this script",
            ),

            // A worker would run with the channels that the page sends along, and in the name of
            // the site that the page gives. Both have to come from the browser before service
            // workers can be used, so for now this doesn't look at `dom_serviceworker_enabled`.
            ScriptToConstellationMessage::ServiceWorkerAlgorithm(_)
            | ScriptToConstellationMessage::ServiceWorkerStateUpdateDone(..)
            | ScriptToConstellationMessage::ForwardDOMMessage(..) => Err(NOT_USED),
            ScriptToConstellationMessage::AcquireWakeLock(_)
            | ScriptToConstellationMessage::ReleaseWakeLock(_) => {
                ensure(pref!(dom_wakelock_enabled), NOT_USED)
            },
            #[cfg(feature = "webgpu")]
            ScriptToConstellationMessage::RequestAdapter(..)
            | ScriptToConstellationMessage::GetWebGPUChan(_) => {
                ensure(pref!(dom_webgpu_enabled), NOT_USED)
            },

            ScriptToConstellationMessage::RegisterWorkerAnimationFrameProvider(..) => {
                let pages = self.worker_animation_frame_providers.values();
                let pages = pages.filter_map(|worker| self.pipelines.get(&worker.pipeline_id));
                ports::check_routers(event_loop_id, pages.map(|page| page.event_loop.id()))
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

    /// Whether `outer` is this page or one around it.
    fn is_at_or_around(&self, outer: PipelineId, page: PipelineId) -> bool {
        outer == page || self.pages_around(page).any(|around| around.id == outer)
    }

    /// The pages around a page, from the inside.
    fn pages_around(&self, page: PipelineId) -> impl Iterator<Item = &Pipeline> {
        std::iter::successors(self.pipelines.get(&page), |page| {
            let frame = self.browsing_contexts.get(&page.browsing_context_id)?;
            self.pipelines.get(&frame.parent_pipeline_id?)
        })
        .skip(1)
    }

    /// Whether the process may ask about a page. It's one of its own or around one of those, or one
    /// of its own pages is in the same tab or in one of the group. Tabs are in the same group if a
    /// page in one of them opened the other, and then their pages can reach each other.
    fn can_see_page(&self, process: ScriptEventLoopId, asked: PipelineId) -> bool {
        let Some(asked) = self.pipelines.get(&asked) else {
            return true;
        };
        self.pipelines
            .values()
            .filter(|page| page.event_loop.id() == process)
            .any(|page| {
                let is_near =
                    page.webview_id == asked.webview_id || Rc::ptr_eq(&page.group, &asked.group);
                (is_near && self.is_shown_or_arrives(page))
                    || (page.webview_id == asked.webview_id
                        && self.is_at_or_around(asked.id, page.id))
            })
    }

    /// Whether a page isn't only in the history, or inside a page that is.
    fn is_shown_or_arrives(&self, page: &Pipeline) -> bool {
        let arrives = || {
            let change = self.webviews.get(&page.webview_id).and_then(|webview| {
                let mut changes = webview.pending_changes.iter();
                changes.find(|change| change.new_pipeline_id == page.id)
            });
            change.is_some_and(|change| {
                let around = match &change.new_browsing_context_info {
                    Some(info) => info.parent_pipeline_id,
                    None => self
                        .browsing_contexts
                        .get(&change.browsing_context_id)
                        .and_then(|frame| frame.parent_pipeline_id),
                };
                around.is_none_or(|around| {
                    self.get_activity(around) == DocumentActivity::FullyActive
                })
            })
        };
        self.get_activity(page.id) == DocumentActivity::FullyActive || arrives()
    }

    /// The page only says that it has a field. Whose it is comes from here.
    pub(super) fn handle_login_field(
        &mut self,
        page: PipelineId,
        fill: GenericCallback<LoginToFill>,
        places: LoginPlaces,
    ) {
        if let Some((tab, origins)) = self.origins_for_login(page) {
            let field = Field {
                page,
                origins,
                places,
            };
            logins::show(tab, field, fill);
        }
    }

    pub(super) fn handle_login_sent(&mut self, page: PipelineId, login: Login) {
        let Some(pipeline) = self.pipelines.get(&page) else {
            return;
        };
        let process = pipeline.event_loop.id();
        // Nobody sends a login without a click or the Enter key.
        if self.person_input.has_chosen(process, Instant::now()) {
            if let Some((tab, origins)) = self.origins_for_login(page) {
                logins::sent(tab, Sent { origins, login });
            }
        }
    }

    /// The person has to have pressed something in the page for each request. A frame only gets a
    /// passkey if all around it is from the same server, because a page that shows another one in a
    /// frame can lead the person to agree to something there.
    pub(super) fn handle_ask_for_passkey(
        &mut self,
        page: PipelineId,
        request: PasskeyRequest,
        answer: GenericCallback<PasskeyAnswer>,
    ) {
        let answer = passkeys::Reply::new(answer);
        let Some(pipeline) = self.pipelines.get(&page) else {
            return;
        };
        let process = pipeline.event_loop.id();
        let Some((tab, origins)) = self.origins_for_login(page) else {
            return;
        };
        if origins.iter().any(|origin| *origin != origins[0])
            || !self.person_input.take_press(process, Instant::now())
        {
            return;
        }
        let asker = questions::shown_page(tab);
        if let Some(asker) = asker {
            passkeys::ASKED.put(passkeys::Asked {
                tab,
                asker,
                origins,
                request,
                answer,
            });
        }
    }

    /// The tab of a page, and its origin if it can have permissions. A frame only can if all around it
    /// is from the same server, because the person decides about the website in the address bar.
    pub(super) fn origin_for_permission(&self, page: PipelineId) -> Option<(WebViewId, String)> {
        let own = self.pipelines.get(&page)?;
        let origin = origin_of_page(own);
        // Without encryption, others on the way could be the website.
        let is_fit = matches!(origin, ImmutableOrigin::Tuple(..))
            && origin.is_potentially_trustworthy()
            && (self.pages_around(page)).all(|page| origin_of_page(page) == origin);
        is_fit.then(|| (own.webview_id, origin.ascii_serialization().into_owned()))
    }

    /// The person has to have pressed something in the page for each question.
    pub(super) fn handle_ask_for_permission(
        &mut self,
        page: PipelineId,
        mut permissions: BTreeSet<Permission>,
        answer: GenericCallback<Option<bool>>,
    ) {
        let answer = permissions::Reply::new(answer);
        let Some((tab, origin)) = self.origin_for_permission(page) else {
            return answer.send(false);
        };
        let of = |permission| permissions::of(tab, &origin, permission);
        if permissions.iter().any(|it| of(*it) == Some(false)) {
            return answer.send(false);
        }
        permissions.retain(|it| of(*it).is_none());
        if permissions.is_empty() {
            return answer.send(true);
        }
        let Some(process) = self.pipelines.get(&page).map(|page| page.event_loop.id()) else {
            return;
        };
        if !self.person_input.take_press(process, Instant::now()) {
            return;
        }
        if let Some(asker) = questions::shown_page(tab) {
            permissions::ASKED.put(permissions::Asked {
                tab,
                asker,
                origin,
                permissions,
                answer,
            });
        }
    }

    pub(super) fn handle_capture(
        &mut self,
        page: PipelineId,
        device: Device,
        sender: GenericSender<Captured>,
    ) {
        if self.get_activity(page) == DocumentActivity::FullyActive
            && let Some((tab, origin)) = self.origin_for_permission(page)
            && permissions::of(tab, &origin, device.permission()) == Some(true)
        {
            let event_loop = self.pipelines.get(&page).map(|page| page.event_loop.id());
            let processes = self.process_manager.sound_processes();
            let process = event_loop.and_then(|id| processes.get(&id).copied());
            captures::begin(tab, page, process, origin, device, sender);
        } else {
            captures::fail(&sender, CaptureError::NotAllowed);
        }
    }

    /// Ends what was begun by pages that have left since then, or that have others around them now.
    pub(super) fn look_at_captures(&self) {
        captures::keep(|capture| {
            self.get_activity(capture.page) == DocumentActivity::FullyActive
                && (self.origin_for_permission(capture.page))
                    .is_some_and(|(tab, origin)| tab == capture.tab && origin == capture.origin)
                && permissions::of(capture.tab, &capture.origin, capture.permission) == Some(true)
        });
    }

    /// Only for a page that could also have the camera and the microphone, whether or not it has them.
    pub(super) fn handle_open_call(&mut self, page: PipelineId, sender: GenericSender<FromNetwork>) {
        self.look_at_calls();
        let refuse = || {
            let _ = sender.send(FromNetwork::Closed);
        };
        let Some((tab, origin)) = self.origin_for_permission(page) else {
            return refuse();
        };
        if self.get_activity(page) != DocumentActivity::FullyActive {
            return refuse();
        }
        let site = (self.pipelines.get(&page))
            .and_then(|page| site_of_origin(&origin_of_page(page)))
            .map_or_else(|| origin.clone(), |site| site.to_string());
        let caller = Caller {
            is_trusted: may_be_seen_or_heard(tab, &origin),
            has_proxy: !pref!(network_http_proxy_uri).is_empty()
                || !pref!(network_https_proxy_uri).is_empty(),
            site,
        };
        let Some(sockets) = sockets::open(caller, sender.clone()) else {
            return refuse();
        };
        self.calls.push(OpenCall {
            tab,
            page,
            origin,
            sockets,
        });
    }

    /// Ends those whose page has left, or has others around it now. They go on if the person turns
    /// the camera and the microphone off, to see and hear the other side, but reach nobody new that
    /// needs the permission.
    pub(super) fn look_at_calls(&mut self) {
        let mut calls = std::mem::take(&mut self.calls);
        // A page can have many, and this happens often, so each page is only looked at once.
        let mut pages = FxHashMap::default();
        calls.retain(|call| {
            let found = pages.entry(call.page).or_insert_with(|| {
                let is_active = self.get_activity(call.page) == DocumentActivity::FullyActive;
                let found = self.origin_for_permission(call.page).filter(|_| is_active);
                found.map(|(tab, origin)| (may_be_seen_or_heard(tab, &origin), tab, origin))
            });
            let Some((is_trusted, tab, origin)) = found else {
                return false;
            };
            call.sockets.trust(*is_trusted);
            !call.sockets.is_over() && *tab == call.tab && *origin == call.origin
        });
        self.calls = calls;
    }

    pub(super) fn handle_get_position(
        &mut self,
        page: PipelineId,
        is_exact: bool,
        answer: GenericCallback<GeolocationResult>,
    ) {
        let is_allowed = (self.origin_for_permission(page))
            .and_then(|(tab, origin)| permissions::of(tab, &origin, Permission::Location));
        let wish = permissions::PositionWish { is_exact, answer };
        if is_allowed == Some(true) {
            permissions::find(wish);
        } else {
            wish.send(Err(GeolocationError::permission_denied("Not allowed")));
        }
    }

    pub(super) fn handle_tell_person(&mut self, page: PipelineId, note: WebsiteNote) {
        if let Some((tab, origin)) = self.origin_for_permission(page)
            && permissions::of(tab, &origin, Permission::Notifications) == Some(true)
        {
            permissions::tell(permissions::Note { tab, origin, note });
        }
    }

    /// A frame of any website may ask, as for the other lists that belong to a field.
    pub(super) fn handle_ask_for_date(
        &mut self,
        page: PipelineId,
        request: DateRequest,
        answer: GenericCallback<String>,
    ) {
        let Some(pipeline) = self.pipelines.get(&page) else {
            return;
        };
        let (tab, process) = (pipeline.webview_id, pipeline.event_loop.id());
        let Some(press) = (self.person_input).take_press_and_place(process, Instant::now()) else {
            return;
        };
        if let Some(asker) = questions::shown_page(tab) {
            dates::ASKED.put(dates::Asked {
                tab,
                page,
                asker,
                press,
                request,
                answer: dates::Reply(answer),
            });
        }
    }

    /// The tab, and the origins of its main page, of all frames on the way down, and of the page
    /// itself. None if they aren't all of one website. The person can't see where a frame is from,
    /// and one of another website could take the place of the field that they mean.
    fn origins_for_login(&self, page: PipelineId) -> Option<(WebViewId, Vec<String>)> {
        let own = self.pipelines.get(&page)?;
        let website = |origin: &ImmutableOrigin| {
            Some((origin.scheme()?.to_owned(), site_of_origin(origin)?))
        };
        let own_website = website(&origin_of_page(own))?;
        let mut origins = vec![];
        for page in std::iter::once(own).chain(self.pages_around(page)) {
            let origin = origin_of_page(page);
            if website(&origin)? != own_website {
                return None;
            }
            origins.push(origin.ascii_serialization().into_owned());
        }
        origins.reverse();
        Some((own.webview_id, origins))
    }

    pub(super) fn handle_title_changed(&mut self, page: PipelineId, title: &str) {
        let Some(pipeline) = self.pipelines.get_mut(&page) else {
            return;
        };
        let title = title.chars().take(LONGEST_TITLE);
        pipeline.title = title.collect::<String>().replace(FAILED, " ");
        let webview_id = pipeline.webview_id;
        self.notify_title(webview_id);
    }

    /// Sends the title of the page that the tab shows now to the window. The window doesn't get
    /// titles from the pages themselves, because only the constellation knows which page is shown.
    pub(super) fn notify_title(&self, webview_id: WebViewId) {
        let shown = self
            .browsing_contexts
            .get(&BrowsingContextId::from(webview_id))
            .and_then(|tab| self.pipelines.get(&tab.pipeline_id));
        if let Some(page) = shown {
            let has_failed = page.event_loop.given_loads().has_failed(page.id);
            let mark = has_failed.then_some(FAILED).into_iter();
            let title: String = mark.chain(page.title.chars()).collect();
            let title = Some(title).filter(|title| !title.is_empty());
            self.embedder_proxy
                .send(EmbedderMsg::ChangePageTitle(webview_id, title));
        }
    }

    pub(super) fn handle_icon_changed(&mut self, page: PipelineId, icon: Icon) {
        let Some(pipeline) = self.pipelines.get_mut(&page) else {
            return;
        };
        pipeline.icon = Some(Arc::new(icon));
        let webview_id = pipeline.webview_id;
        self.show_icon(webview_id);
    }

    /// Only the main page has an icon, and none if there's an error in its place.
    pub(super) fn show_icon(&self, webview_id: WebViewId) {
        let shown = self
            .browsing_contexts
            .get(&BrowsingContextId::from(webview_id))
            .and_then(|tab| self.pipelines.get(&tab.pipeline_id))
            .filter(|page| !page.event_loop.given_loads().has_failed(page.id));
        icons::show(webview_id, shown.and_then(|page| page.icon.clone()));
    }

    /// The origin of a page, and those of the pages around it as it may know them:
    /// <https://html.spec.whatwg.org/multipage/#internal-ancestor-origin-objects-list-creation-steps>.
    /// The page could tell this itself, but not while it's busy, and a hacked one could lie.
    pub(super) fn origin_and_ancestors(
        &self,
        page: PipelineId,
    ) -> Option<(OriginSnapshot, Vec<ImmutableOrigin>)> {
        let own = self.pipelines.get(&page).into_iter();
        let mut pages: Vec<_> = own.chain(self.pages_around(page)).collect();
        let mut origin = origin_of_page(pages.pop()?);
        let mut ancestors = vec![];
        for page in pages.into_iter().rev() {
            let own = origin_of_page(page);
            let policy = page.target_snapshot_params.iframe_element_referrer_policy;
            let around = std::mem::replace(&mut origin, own);
            let is_masked = policy == ReferrerPolicy::NoReferrer
                || (policy == ReferrerPolicy::SameOrigin && around != origin);
            ancestors.insert(0, around.clone());
            for ancestor in &mut ancestors {
                if !is_masked || *ancestor != around {
                    break;
                }
                *ancestor = ImmutableOrigin::new_opaque();
            }
        }
        Some((MutableOrigin::new(origin).snapshot(), ancestors))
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
        history_handling: NavigationHistoryBehavior,
        load: FrameLoad,
    ) {
        let Some(parent) = self.pipelines.get(&parent_pipeline_id) else {
            return warn!("{parent_pipeline_id}: Child loaded after closure");
        };

        let ticket = PipelineId::new();
        let target_snapshot_params = load.target_snapshot_params;
        let mut shown = load.load_data.clone();
        shown.creator_pipeline_id = Some(ticket);
        keep_what_rules_ask_for(&mut shown.url);
        shown.method = Method::GET;
        shown.data = None;
        shown.headers = HeaderMap::new();
        shown.referrer = Referrer::NoReferrer;
        shown.js_eval_result = None;
        shown.crash = None;
        shown.srcdoc = String::new();
        shown.about_base_url = None;
        shown.policy_container = None;

        let relayed = self
            .relayed_frame_loads
            .entry(browsing_context_id)
            .or_default();
        for earlier in relayed.iter_mut() {
            earlier.load = None;
        }
        relayed.push(RelayedFrameLoad {
            ticket,
            load: Some(load),
        });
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

    /// Which relayed load of the frame a page has started, if it isn't one of its own.
    fn find_relayed_frame_load(&self, load: &IFrameLoadInfoWithData) -> Option<usize> {
        let ticket = load.load_data.creator_pipeline_id?;
        self.relayed_frame_loads
            .get(&load.info.browsing_context_id)?
            .iter()
            .position(|relayed| relayed.ticket == ticket)
    }

    /// The other half of [`Self::relay_frame_load`]: returns the real load, or the one of the page
    /// around the frame itself. None if a newer relayed load is still on its way.
    pub(super) fn take_relayed_frame_load(
        &mut self,
        load: &IFrameLoadInfoWithData,
    ) -> Option<FrameLoad> {
        let frame = load.info.browsing_context_id;
        if let Some(position) = self.find_relayed_frame_load(load) {
            let Entry::Occupied(mut relayed) = self.relayed_frame_loads.entry(frame) else {
                return None;
            };
            // The answers come in the same order as the loads.
            let answered = relayed.get_mut().drain(..=position).next_back();
            if relayed.get().is_empty() {
                relayed.remove();
            }
            let mut real = answered?.load?;
            let around = load.load_data.policy_container.as_deref().cloned();
            add_rules_around(&mut real.load_data, Some(&around.unwrap_or_default()));
            return Some(real);
        }

        let mut own = FrameLoad::new(load.load_data.clone(), load.info.target_snapshot_params);
        add_rules_around(&mut own.load_data, None);
        // The page around the frame started this before it saw the relayed load. It will wait for
        // its answer to that one, so that has to bring the same page.
        if let Some(relayed) = self
            .relayed_frame_loads
            .get_mut(&frame)
            .and_then(|relayed| relayed.last_mut())
        {
            relayed.load = Some(own.clone());
        }
        Some(own)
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
        let mut load_data = redirect.load_data.clone();
        // The person has chosen where a link leads to. More would let a server try one website after
        // the other, and see at which ones the vault asks before the next request comes.
        load_data.has_transient_activation &= cross_site_redirects <= 1;

        let Some(change) = self.webviews.get(&webview_id).and_then(|webview| {
            webview
                .pending_changes
                .iter()
                .find(|change| change.new_pipeline_id == pipeline_id)
        }) else {
            return warn!("{pipeline_id}: Redirected, but isn't loading");
        };
        let browsing_context_id = change.browsing_context_id;
        // The window can have another size by now.
        let viewport_details = self
            .browsing_contexts
            .get(&browsing_context_id)
            .map_or(change.viewport_details, |context| context.viewport_details);
        let replace = change.replace.clone();
        let new_browsing_context_info = change.new_browsing_context_info.clone();

        if cross_site_redirects > MOST_REDIRECTS {
            return redirect.finish(NetworkError::TooManyRedirects);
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
                history_handling,
                FrameLoad {
                    cross_site_redirects,
                    history_entry: replace.filter(|entry| entry.alive_pipeline_id().is_none()),
                    ..FrameLoad::new(load_data, target_snapshot_params)
                },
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
            webview.load_goes_on_as(pipeline_id, new_pipeline_id);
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

fn process(event_loop: &EventLoop) -> Process {
    Process {
        id: event_loop.id(),
        site: event_loop.site().clone(),
    }
}

/// Doesn't depend on anything that the page says.
fn origin_of_page(page: &Pipeline) -> ImmutableOrigin {
    if is_page_sandboxed(page) {
        ImmutableOrigin::new_opaque()
    } else {
        origin_of_source(page)
    }
}

fn may_be_seen_or_heard(tab: WebViewId, origin: &str) -> bool {
    let mut devices = [Permission::Camera, Permission::Microphone].into_iter();
    devices.any(|it| permissions::of(tab, origin, it) == Some(true))
}

/// The way to the network that a page has for a call.
pub(super) struct OpenCall {
    tab: WebViewId,
    page: PipelineId,
    origin: String,
    sockets: sockets::Sockets,
}

/// The origin of where the page came from, as if it weren't in a sandbox.
fn origin_of_source(page: &Pipeline) -> ImmutableOrigin {
    match &page.load_data.load_origin {
        LoadOrigin::Script(origin) if is_blank_or_srcdoc(&page.load_data.url) => {
            origin.immutable().clone()
        },
        _ => (page.event_loop.given_loads().origin(page.id))
            .unwrap_or_else(|| page.load_data.url.origin()),
    }
}

/// Whether a page can have this address, now or in the history. The browser says so in the address
/// bar, and tells it to whoever the person signs in to.
fn may_be_at(page: &Pipeline, address: &ServoUrl) -> bool {
    is_from(&origin_of_source(page), address)
}

/// Whether a load is the empty page that every frame starts with.
fn starts_empty(load_data: &LoadData) -> bool {
    load_data.url.as_str() == "about:blank" && load_data.js_eval_result.is_none()
}

/// Tells the page that there is nothing, because some of Servo's code can't go on without an
/// answer. The others notice that the channel for the answer closes.
fn refuse(message: ScriptToConstellationMessage) {
    let _ = match message {
        ScriptToConstellationMessage::GetTopForBrowsingContext(_, answer) => answer.send(None),
        ScriptToConstellationMessage::GetBrowsingContextInfo(_, answer) => answer.send(None),
        ScriptToConstellationMessage::GetChildBrowsingContextCount(_, answer) => answer.send(0),
        ScriptToConstellationMessage::GetChildBrowsingContextId(_, _, answer) => answer.send(None),
        ScriptToConstellationMessage::GetDocumentOriginDetails(_, answer) => answer.send(None),
        ScriptToConstellationMessage::IsCurrentlyFullyActive(_, answer) => answer.send(false),
        ScriptToConstellationMessage::RemoveIFrame(_, answer) => answer.send(vec![]),
        ScriptToConstellationMessage::CreateAuxiliaryWebView(request) => {
            request.response_sender.send(None)
        },
        _ => Ok(()),
    };
}
