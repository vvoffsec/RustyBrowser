/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The page loads that the browser gave to a process. A process can only ask the network for
//! these pages, in the way that the browser knows, and only follow redirects that a server sent.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use http::header::{ACCEPT, ACCEPT_LANGUAGE};
use net_traits::blob_url_store::UrlWithBlobClaim;
use net_traits::policy_container::RequestPolicyContainer;
use net_traits::request::{InsecureRequestsPolicy, Origin, RequestBuilder};
use net_traits::response::ResponseInit;
use net_traits::{FetchResponseMsg, NetworkError};
use servo_base::id::PipelineId;
use servo_constellation_traits::{LoadData, LoadOrigin};
use servo_url::{ImmutableOrigin, MutableOrigin, ServoUrl};

use crate::page_loads::follow;
use crate::site::{Site, is_blank_or_srcdoc};

/// The constellation adds the loads, and the checkpoint of the process uses them up.
#[derive(Clone, Default)]
pub(crate) struct GivenLoads(Arc<Mutex<HashMap<PipelineId, GivenLoad>>>);

struct GivenLoad {
    load_data: LoadData,
    /// The addresses that it had so far, the current one last.
    addresses: Vec<ServoUrl>,
    /// Whether a server of another origin than the page that started it has sent it on.
    /// <https://fetch.spec.whatwg.org/#concept-request-tainted-origin>
    is_tainted: bool,
    step: Step,
}

enum Step {
    New,
    /// The network was asked for it.
    Asked,
    Redirected(ResponseInit),
}

/// What happens to a load that a server sent somewhere else.
pub(crate) enum Redirect {
    /// It stays in this process. The load is the one for the new address.
    Within(ResponseInit, Box<LoadData>),
    /// It's for another site.
    Away(Box<LoadData>),
    Failed(NetworkError),
}

const NOT_GIVEN: &str = "the browser didn't ask for this page";

impl GivenLoads {
    fn loads(&self) -> MutexGuard<'_, HashMap<PipelineId, GivenLoad>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// This has to happen before the process gets the load.
    pub(crate) fn give(&self, page: PipelineId, load_data: &LoadData) {
        // The process has these already.
        if is_blank_or_srcdoc(&load_data.url) || load_data.js_eval_result.is_some() {
            return;
        }
        let load = GivenLoad {
            load_data: load_data.clone(),
            addresses: vec![load_data.url.clone()],
            is_tainted: false,
            step: Step::New,
        };
        self.loads().insert(page, load);
    }

    pub(crate) fn forget(&self, page: PipelineId) {
        self.loads().remove(&page);
    }

    /// Makes `request` the one for the page that it says it's for.
    pub(crate) fn start(&self, request: &mut RequestBuilder) -> Result<(), &'static str> {
        let mut loads = self.loads();
        let load = request
            .pipeline_id
            .and_then(|page| loads.get_mut(&page))
            .filter(|load| matches!(load.step, Step::New))
            .ok_or(NOT_GIVEN)?;
        load.fill_in(request)?;
        load.step = Step::Asked;
        Ok(())
    }

    /// Remembers where the network says that the page is.
    pub(crate) fn answered(&self, page: PipelineId, message: &FetchResponseMsg) {
        let FetchResponseMsg::ProcessResponse(_, answer) = message else {
            return;
        };
        let mut loads = self.loads();
        let Some(load) = loads.get_mut(&page) else {
            return;
        };
        let is_web = |url: &ServoUrl| matches!(url.scheme(), "http" | "https");
        // The same condition as in the code of the page, which then follows the redirect.
        let redirect = answer
            .as_ref()
            .ok()
            .map(|answer| answer.metadata())
            .filter(|answer| matches!(&answer.location_url, Some(Ok(url)) if is_web(url)));
        let Some(redirect) = redirect else {
            loads.remove(&page);
            return;
        };
        // The network can have changed it to https.
        load.load_data.url = redirect.final_url.clone();
        load.addresses.pop();
        load.addresses.push(redirect.final_url.clone());
        load.step = Step::Redirected(ResponseInit {
            url: redirect.final_url.clone(),
            headers: redirect
                .headers
                .as_ref()
                .map(|headers| headers.clone().into_inner())
                .unwrap_or_default(),
            status_code: redirect.status.try_code().map_or(200, |code| code.as_u16()),
            referrer: redirect.referrer.clone(),
            location_url: redirect.location_url.clone(),
        });
    }

    /// The page wants to follow a redirect. What it says about the answer isn't used.
    pub(crate) fn redirect(
        &self,
        request: &mut RequestBuilder,
        site: &Site,
    ) -> Result<Redirect, &'static str> {
        let mut loads = self.loads();
        let page = request.pipeline_id.ok_or(NOT_GIVEN)?;
        let load = loads.get_mut(&page).ok_or(NOT_GIVEN)?;
        let Step::Redirected(answer) = &load.step else {
            return Err("no server sent this page somewhere else");
        };
        let answer = answer.clone();
        let Some(Ok(location)) = answer.location_url.clone() else {
            return Err("there's no address to go to");
        };

        if site.may_show(&location) {
            // The network code follows the redirect itself, so it needs the load from before.
            load.fill_in(request)?;
            load.follow(&answer, &location);
            load.step = Step::Asked;
            let load_data = Box::new(load.load_data.clone());
            return Ok(Redirect::Within(answer, load_data));
        }

        load.follow(&answer, &location);
        let Some(GivenLoad {
            mut load_data,
            is_tainted,
            ..
        }) = loads.remove(&page)
        else {
            return Err(NOT_GIVEN);
        };
        // The new process doesn't know the servers that it came by.
        if is_tainted {
            let nobody = MutableOrigin::new(ImmutableOrigin::new_opaque());
            load_data.load_origin = LoadOrigin::Script(nobody.snapshot());
        }
        if let Some(body) = &mut load_data.data {
            if body.source_is_null() {
                return Ok(Redirect::Failed(NetworkError::ConnectionFailure));
            }
            body.extract_source();
        }
        Ok(Redirect::Away(Box::new(load_data)))
    }
}

impl GivenLoad {
    /// Replaces everything in `request` that matters to a server or to the page that started it.
    fn fill_in(&self, request: &mut RequestBuilder) -> Result<(), &'static str> {
        let load_data = &self.load_data;
        let client = request
            .client
            .as_mut()
            .ok_or("it doesn't say which site it's from")?;
        let policy_container = load_data.policy_container.clone().unwrap_or_default();
        client.origin = Origin::Origin(match &load_data.load_origin {
            LoadOrigin::Script(origin) => origin.immutable().clone(),
            _ => ImmutableOrigin::new_opaque(),
        });
        client.policy_container = policy_container.clone();
        client.insecure_requests_policy = load_data
            .inherited_insecure_requests_policy
            .unwrap_or(InsecureRequestsPolicy::DoNotUpgrade);
        client.upgrade_insecure_navigations_set =
            load_data.inherited_upgrade_insecure_navigations_set.clone();
        client.has_trustworthy_ancestor_origin = load_data.has_trustworthy_ancestor_origin;
        request.origin = client.origin.clone();
        request.policy_container = RequestPolicyContainer::PolicyContainer(policy_container);

        let without_claim = UrlWithBlobClaim::from_url_without_having_claimed_blob;
        request.url = without_claim(load_data.url.clone());
        request.url_list = self.addresses.iter().cloned().map(without_claim).collect();
        request.method = load_data.method.clone();
        request.body = load_data.data.clone();
        request.referrer = load_data.referrer.clone();
        request.referrer_policy = load_data.referrer_policy;
        request.destination = load_data.destination;
        request.crash = load_data.crash.clone();
        request.user_activation = load_data.has_transient_activation;
        request.reload_navigation = load_data.reload_navigation;
        request.history_navigation = load_data.history_navigation;

        // The page's code only adds these two.
        let mut headers = load_data.headers.clone();
        for name in [ACCEPT, ACCEPT_LANGUAGE] {
            if let Some(value) = request.headers.get(&name)
                && !headers.contains_key(&name)
            {
                headers.insert(name, value.clone());
            }
        }
        request.headers = headers;
        Ok(())
    }

    fn follow(&mut self, answer: &ResponseInit, location: &ServoUrl) {
        let from = self.load_data.url.origin();
        if let LoadOrigin::Script(origin) = &self.load_data.load_origin
            && *origin.immutable() != from
            && location.origin() != from
        {
            self.is_tainted = true;
        }
        follow(&mut self.load_data, answer, location.clone());
        self.addresses.push(location.clone());
    }
}
