/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The page loads that the browser gave to a process. A process can only ask the network for
//! these pages, in the way that the browser knows, and only follow redirects that a server sent.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use content_security_policy::sandboxing_directive::{
    SandboxingFlagSet, parse_a_sandboxing_directive,
};
use http::header::{ACCEPT, ACCEPT_LANGUAGE, CONTENT_SECURITY_POLICY};
use net::http_loader::extract_source;
use net::passwords::remove_from_address;
use net::same_site::PERSON;
use net_traits::blob_url_store::UrlWithBlobClaim;
use net_traits::policy_container::RequestPolicyContainer;
use net_traits::request::{InsecureRequestsPolicy, Origin, RequestBuilder};
use net_traits::response::ResponseInit;
use net_traits::{FetchMetadata, FetchResponseMsg, NetworkError};
use servo_base::id::PipelineId;
use servo_constellation_traits::{LoadData, LoadOrigin};
use servo_url::{ImmutableOrigin, MutableOrigin, ServoUrl};

use crate::connections::{Answered, from_answer};
use crate::page_loads::{follow, form_may_go_to};
use crate::private_answers::{cannot_be_shown, is_file, is_pdf};
use crate::site::{Site, is_blank_or_srcdoc};

/// The constellation adds the loads, and the checkpoint of the process uses them up.
#[derive(Clone, Default)]
pub(crate) struct GivenLoads(Arc<Mutex<Loads>>);

#[derive(Default)]
struct Loads {
    running: HashMap<PipelineId, GivenLoad>,
    /// The sandboxes that servers put their pages into. If the browser shows a page of its own instead
    /// of one, that has another origin than its address too.
    sandboxes: HashMap<PipelineId, SandboxingFlagSet>,
    /// The pages that came encrypted.
    encrypted: HashMap<PipelineId, Answered>,
    /// The pages that couldn't be loaded, so that the browser shows an error in their place.
    failed: HashSet<PipelineId>,
    /// Where the answers for the pages came from. A page can't change that.
    origins: HashMap<PipelineId, ImmutableOrigin>,
}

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

/// A page load that turned out to be a file.
pub(crate) struct ArrivedFile {
    /// Whether the person has just chosen it.
    pub(crate) was_chosen: bool,
    /// Whether the page that asked for it may save files.
    pub(crate) is_allowed: bool,
    /// What the page calls it, if the page wants to have it saved. That can be empty.
    pub(crate) name: Option<String>,
    /// The page that asked for it, or nothing if that was the person.
    pub(crate) starter: Option<ImmutableOrigin>,
    pub(crate) url: ServoUrl,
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
    fn loads(&self) -> MutexGuard<'_, Loads> {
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
        self.loads().running.insert(page, load);
    }

    pub(crate) fn forget(&self, page: PipelineId) {
        let mut loads = self.loads();
        loads.running.remove(&page);
        loads.sandboxes.remove(&page);
        loads.encrypted.remove(&page);
        loads.failed.remove(&page);
        loads.origins.remove(&page);
    }

    /// Whether the person wants to read what the server sends.
    pub(crate) fn shows_source(&self, page: PipelineId) -> bool {
        let loads = self.loads();
        (loads.running.get(&page)).is_some_and(|load| load.load_data.shows_source)
    }

    pub(crate) fn fail(&self, page: PipelineId) {
        self.loads().failed.insert(page);
    }

    /// Whether there's only an error in the place of this page. Also if it's shown although nobody
    /// has answered it, because the checkpoint refused it.
    pub(crate) fn has_failed(&self, page: PipelineId) -> bool {
        let loads = self.loads();
        loads.failed.contains(&page) || loads.running.contains_key(&page)
    }

    /// The origin of the address that this page really came from, or still comes from. Nothing if it
    /// needed no load.
    pub(crate) fn origin(&self, page: PipelineId) -> Option<ImmutableOrigin> {
        let loads = self.loads();
        let answered = loads.origins.get(&page).cloned();
        answered.or_else(|| Some(loads.running.get(&page)?.load_data.url.origin()))
    }

    /// Whether this page has an origin of its own because of the server's answer.
    pub(crate) fn is_sandboxed(&self, page: PipelineId) -> bool {
        let flag = SandboxingFlagSet::SANDBOXED_ORIGIN_BROWSING_CONTEXT_FLAG;
        self.sandbox_from_server(page).contains(flag)
    }

    pub(crate) fn sandbox_from_server(&self, page: PipelineId) -> SandboxingFlagSet {
        let sandbox = self.loads().sandboxes.get(&page).copied();
        sandbox.unwrap_or_default()
    }

    /// How this page came here, if it was encrypted.
    pub(crate) fn connection(&self, page: PipelineId) -> Option<Answered> {
        self.loads().encrypted.get(&page).cloned()
    }

    /// Makes `request` the one for the page that it says it's for.
    pub(crate) fn start(&self, request: &mut RequestBuilder) -> Result<(), &'static str> {
        let mut loads = self.loads();
        let load = request
            .pipeline_id
            .and_then(|page| loads.running.get_mut(&page))
            .filter(|load| matches!(load.step, Step::New))
            .ok_or(NOT_GIVEN)?;
        load.fill_in(request)?;
        load.step = Step::Asked;
        load.addresses.iter_mut().for_each(remove_from_address);
        remove_from_address(&mut load.load_data.url);
        Ok(())
    }

    /// Remembers where the network says that the page is. Returns the file if it is one instead of a
    /// page, see `downloads.rs`.
    pub(crate) fn answered(
        &self,
        page: PipelineId,
        message: &FetchResponseMsg,
    ) -> Option<ArrivedFile> {
        let FetchResponseMsg::ProcessResponse(_, answer) = message else {
            return None;
        };
        let shown = answer.as_ref().map(|answer| answer.metadata());
        // The browser shows a page of its own instead.
        let is_replaced = shown.is_ok_and(|answer| cannot_be_shown(answer) && !is_file(answer));
        let mut sandbox = answer.as_ref().map(sandbox_in).unwrap_or_default();
        if is_replaced {
            sandbox |= SandboxingFlagSet::SANDBOXED_ORIGIN_BROWSING_CONTEXT_FLAG;
        }
        let mut loads = self.loads();
        let load = loads.running.get_mut(&page)?;
        let is_web = |url: &ServoUrl| matches!(url.scheme(), "http" | "https");
        // The same condition as in the code of the page, which then follows the redirect.
        let redirect = answer
            .as_ref()
            .ok()
            .map(|answer| answer.metadata())
            .filter(|answer| matches!(&answer.location_url, Some(Ok(url)) if is_web(url)));
        let Some(redirect) = redirect else {
            let GivenLoad { load_data, .. } = loads.running.remove(&page)?;
            if load_data.download.is_some() || shown.is_ok_and(is_file) {
                let flag = SandboxingFlagSet::SANDBOXED_DOWNLOADS_BROWSING_CONTEXT_FLAG;
                let was_chosen = load_data.has_transient_activation
                    || matches!(load_data.load_origin, LoadOrigin::Constellation);
                // The question whether to save it belongs to the main page of the tab, so another site
                // can't bring it up without a click.
                let is_foreign = load_data.is_foreign == Some(true);
                return Some(ArrivedFile {
                    was_chosen,
                    is_allowed: !load_data.creation_sandboxing_flag_set.contains(flag)
                        && !load_data.starter_saves_no_files
                        && (was_chosen || !is_foreign),
                    name: load_data.download,
                    starter: match load_data.load_origin {
                        LoadOrigin::Script(origin) => Some(origin.immutable().clone()),
                        _ => None,
                    },
                    url: load_data.url,
                });
            }
            // The network can have changed it to https here too.
            let address = shown.map_or(&load_data.url, |answer| &answer.final_url);
            loads.origins.insert(page, address.origin());
            if !sandbox.is_empty() {
                loads.sandboxes.insert(page, sandbox);
            }
            if answer.is_err() {
                loads.failed.insert(page);
            }
            if let Ok(answer) = answer
                && (!is_replaced || is_pdf(answer.metadata()))
                && let Some(answered) = from_answer(answer.metadata())
            {
                loads.encrypted.insert(page, answered);
            }
            return None;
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
        None
    }

    /// The page wants to follow a redirect. What it says about the answer isn't used.
    pub(crate) fn redirect(
        &self,
        request: &mut RequestBuilder,
        site: &Site,
    ) -> Result<Redirect, &'static str> {
        let mut loads = self.loads();
        let page = request.pipeline_id.ok_or(NOT_GIVEN)?;
        let load = loads.running.get_mut(&page).ok_or(NOT_GIVEN)?;
        let Step::Redirected(answer) = &load.step else {
            return Err("no server sent this page somewhere else");
        };
        let answer = answer.clone();
        let Some(Ok(location)) = answer.location_url.clone() else {
            return Err("there's no address to go to");
        };
        if !form_may_go_to(&load.load_data, &location) {
            loads.running.remove(&page);
            return Ok(Redirect::Failed(NetworkError::ContentSecurityPolicy));
        }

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
        }) = loads.running.remove(&page)
        else {
            return Err(NOT_GIVEN);
        };
        // The new process doesn't know the servers that it came by.
        if is_tainted {
            let nobody = MutableOrigin::new(ImmutableOrigin::new_opaque());
            load_data.load_origin = LoadOrigin::Script(nobody.snapshot());
        }
        let body = load_data.data.as_mut();
        if body.as_ref().is_some_and(|body| body.source_is_null()) {
            return Ok(Redirect::Failed(NetworkError::ConnectionFailure));
        }
        if let Err(error) = extract_source(body) {
            return Ok(Redirect::Failed(error));
        }
        Ok(Redirect::Away(Box::new(load_data)))
    }
}

/// The sandbox that the server puts its page into:
/// <https://html.spec.whatwg.org/multipage/#csp-derived-sandboxing-flags>.
fn sandbox_in(answer: &FetchMetadata) -> SandboxingFlagSet {
    let Some(headers) = &answer.metadata().headers else {
        return SandboxingFlagSet::empty();
    };
    // Finds the same as the code of the page: the first of these directives in each policy counts,
    // and those that aren't ASCII don't. But `CspList` takes seconds for a long header, and here
    // every site would have to wait.
    let policies = headers
        .get_all(CONTENT_SECURITY_POLICY)
        .iter()
        .flat_map(|policies| policies.as_bytes().split(|byte| *byte == b','));
    let sandboxes = policies.filter_map(|policy| {
        policy
            .split(|byte| *byte == b';')
            .filter(|directive| directive.is_ascii())
            .filter_map(|directive| str::from_utf8(directive).ok())
            .find_map(|directive| {
                let mut words = directive.split_ascii_whitespace();
                let is_sandbox = words.next()?.eq_ignore_ascii_case("sandbox");
                is_sandbox.then(|| words.map(str::to_owned).collect::<Vec<_>>())
            })
            .map(|words| parse_a_sandboxing_directive(&words))
    });
    sandboxes.fold(SandboxingFlagSet::empty(), |all, one| all | one)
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
            _ if load_data.is_typed => PERSON.clone(),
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
        // The page can only name files of its own.
        let is_of_page = matches!(self.load_data.load_origin, LoadOrigin::Script(_));
        if is_of_page && location.origin() != from {
            self.load_data.download = None;
        }
        follow(&mut self.load_data, answer, location.clone());
        self.addresses.push(location.clone());
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use http::HeaderValue;
    use http::header::{CONTENT_SECURITY_POLICY_REPORT_ONLY, CONTENT_TYPE, HeaderName};
    use net_traits::request::{Referrer, RequestClient};
    use net_traits::{Metadata, ServoNamedGroup, TlsSecurityInfo};
    use rustls::NamedGroup;
    use servo_base::id::TEST_PIPELINE_ID;

    use super::*;
    use crate::connections::Connection;
    use crate::page_loads::is_from;

    const RULES: HeaderName = CONTENT_SECURITY_POLICY;

    fn answer(headers: &[(HeaderName, &str)]) -> FetchMetadata {
        let mut answer = Metadata::default(ServoUrl::parse("https://a.example").unwrap());
        let headers = headers.iter().map(|(name, value)| {
            (
                name.clone(),
                HeaderValue::from_bytes(value.as_bytes()).unwrap(),
            )
        });
        answer.headers = Some(hyper_serde::Serde(headers.collect()));
        FetchMetadata::Unfiltered(answer)
    }

    fn is_put(headers: &[(HeaderName, &str)]) -> bool {
        sandbox_in(&answer(headers))
            .contains(SandboxingFlagSet::SANDBOXED_ORIGIN_BROWSING_CONTEXT_FLAG)
    }

    #[test]
    fn a_server_can_put_its_page_into_a_sandbox() {
        let same_origin = "sandbox allow-scripts allow-same-origin";
        assert!(is_put(&[(RULES, "sandbox")]));
        assert!(is_put(&[(
            RULES,
            "default-src 'self'; Sandbox allow-scripts"
        )]));
        assert!(is_put(&[(RULES, "default-src 'self', sandbox")]));
        assert!(is_put(&[
            (RULES, "img-src *"),
            (RULES, "sandbox"),
            (RULES, same_origin)
        ]));
        assert!(!is_put(&[]));
        assert!(!is_put(&[(
            RULES,
            "default-src 'self'; report-uri sandbox"
        )]));
        // Every policy counts, but only the first of these directives in each one.
        assert!(is_put(&[(RULES, same_origin), (RULES, "sandbox")]));
        assert!(is_put(&[(RULES, &format!("{same_origin}, sandbox"))]));
        assert!(!is_put(&[(RULES, &format!("{same_origin}; sandbox"))]));
        assert!(!is_put(&[(RULES, same_origin), (RULES, same_origin)]));
        // Only the directive with the odd character is left out.
        assert!(is_put(&[(RULES, "sandbox; report-uri /é")]));
        assert!(is_put(&[(RULES, "sandbox é; sandbox")]));
        assert!(!is_put(&[(RULES, "sandbox é")]));
        assert!(!is_put(&[(CONTENT_SECURITY_POLICY_REPORT_ONLY, "sandbox")]));
    }

    #[test]
    fn a_page_of_the_browser_itself_has_its_own_origin() {
        let has_own_origin = |status: u16, headers: &[_]| {
            let loads = GivenLoads::default();
            let address = ServoUrl::parse("https://a.example").unwrap();
            let load_data = LoadData::new_for_new_unrelated_webview(address);
            loads.give(TEST_PIPELINE_ID, &load_data);
            let mut answer = answer(headers).metadata().clone();
            answer.status = http::StatusCode::from_u16(status).unwrap().into();
            let answer = Ok(FetchMetadata::Unfiltered(answer));
            let answer = FetchResponseMsg::ProcessResponse(Default::default(), answer);
            assert!(loads.has_failed(TEST_PIPELINE_ID));
            loads.answered(TEST_PIPELINE_ID, &answer);
            assert!(!loads.has_failed(TEST_PIPELINE_ID));
            loads.is_sandboxed(TEST_PIPELINE_ID)
        };
        for shown in [
            "text/html",
            "text/plain",
            "image/png",
            "application/gpx+xml",
        ] {
            assert!(!has_own_origin(200, &[(CONTENT_TYPE, shown)]), "{shown}");
        }
        assert!(!has_own_origin(200, &[]));
        assert!(has_own_origin(200, &[(RULES, "sandbox")]));
        assert!(has_own_origin(
            200,
            &[(CONTENT_TYPE, "application/pdf; a=b")]
        ));
        // These are files, but with an error, the browser says that it can't show them.
        for unknown in ["application/x-notes; a=b", "font/woff2"] {
            let headers = [(CONTENT_TYPE, unknown)];
            assert!(!has_own_origin(200, &headers), "{unknown}");
            assert!(has_own_origin(404, &headers), "{unknown}");
        }
    }

    #[test]
    fn a_page_only_names_files_of_its_own() {
        let page = ServoUrl::parse("https://a.example").unwrap();
        let by_page = LoadOrigin::Script(MutableOrigin::new(page.origin()).snapshot());
        let names = |by: &LoadOrigin, ways: &[&str], flags| {
            let loads = GivenLoads::default();
            let mut load_data = LoadData::new_for_new_unrelated_webview(page.clone());
            load_data.load_origin = by.clone();
            load_data.download = Some("name".into());
            load_data.creation_sandboxing_flag_set = flags;
            loads.give(TEST_PIPELINE_ID, &load_data);
            for way in ways {
                let way = ServoUrl::parse(way).unwrap();
                let answer = ResponseInit {
                    url: page.clone(),
                    headers: Default::default(),
                    status_code: 302,
                    referrer: None,
                    location_url: Some(Ok(way.clone())),
                };
                let mut loads = loads.loads();
                let load = loads.running.get_mut(&TEST_PIPELINE_ID).unwrap();
                load.follow(&answer, &way);
            }
            let answer = Ok(answer(&[(CONTENT_TYPE, "text/html")]));
            let answer = FetchResponseMsg::ProcessResponse(Default::default(), answer);
            let file = loads.answered(TEST_PIPELINE_ID, &answer);
            file.map(|file| (file.name.unwrap(), file.is_allowed))
        };
        let none = SandboxingFlagSet::empty();
        let saved = Some(("name".into(), true));
        let (own, other) = ("https://a.example/2", "https://b.example/");
        assert_eq!(names(&by_page, &[], none), saved);
        assert_eq!(names(&by_page, &[own], none), saved);
        assert_eq!(names(&by_page, &[other], none), None);
        assert_eq!(names(&by_page, &[other, own], none), None);
        // The person has asked for this one.
        assert_eq!(names(&LoadOrigin::Constellation, &[other], none), saved);
        let flag = SandboxingFlagSet::SANDBOXED_DOWNLOADS_BROWSING_CONTEXT_FLAG;
        let refused = Some(("name".into(), false));
        assert_eq!(names(&by_page, &[], flag), refused);
    }

    #[test]
    fn a_page_that_could_not_be_loaded_is_known() {
        let loads = GivenLoads::default();
        let address = ServoUrl::parse("https://a.example").unwrap();
        let load_data = LoadData::new_for_new_unrelated_webview(address);
        loads.give(TEST_PIPELINE_ID, &load_data);
        let answer = Err(NetworkError::ConnectionFailure);
        let answer = FetchResponseMsg::ProcessResponse(Default::default(), answer);
        assert!(loads.answered(TEST_PIPELINE_ID, &answer).is_none());
        assert!(loads.has_failed(TEST_PIPELINE_ID));
        let origin = loads.origin(TEST_PIPELINE_ID).unwrap();
        assert_eq!(origin.ascii_serialization(), "https://a.example");
        loads.forget(TEST_PIPELINE_ID);
        assert!(!loads.has_failed(TEST_PIPELINE_ID));
    }

    #[test]
    fn other_sites_save_no_files_without_a_click() {
        let is_allowed = |was_chosen, is_foreign| {
            let loads = GivenLoads::default();
            let address = ServoUrl::parse("https://a.example").unwrap();
            let mut load_data = LoadData::new_for_new_unrelated_webview(address.clone());
            let origin = MutableOrigin::new(address.origin());
            load_data.load_origin = LoadOrigin::Script(origin.snapshot());
            load_data.has_transient_activation = was_chosen;
            load_data.is_foreign = Some(is_foreign);
            loads.give(TEST_PIPELINE_ID, &load_data);
            let answer = Ok(answer(&[(CONTENT_TYPE, "application/zip")]));
            let answer = FetchResponseMsg::ProcessResponse(Default::default(), answer);
            let file = loads.answered(TEST_PIPELINE_ID, &answer).unwrap();
            assert_eq!(file.was_chosen, was_chosen);
            assert_eq!(file.starter, Some(address.origin()));
            file.is_allowed
        };
        assert!(is_allowed(false, false) && is_allowed(true, true));
        assert!(!is_allowed(false, true));
    }

    #[test]
    fn only_the_network_gets_a_password_in_an_address() {
        let loads = GivenLoads::default();
        let address = ServoUrl::parse("https://a:b@a.example/").unwrap();
        let load_data = LoadData::new_for_new_unrelated_webview(address.clone());
        loads.give(TEST_PIPELINE_ID, &load_data);
        let without_claim = UrlWithBlobClaim::from_url_without_having_claimed_blob;
        let from_page = without_claim(ServoUrl::parse("https://a.example/").unwrap());
        let mut request = RequestBuilder::new(None, from_page, Referrer::NoReferrer)
            .pipeline_id(Some(TEST_PIPELINE_ID))
            .client(RequestClient {
                preloaded_resources: Default::default(),
                policy_container: Default::default(),
                origin: Origin::Origin(address.origin()),
                is_nested_browsing_context: false,
                insecure_requests_policy: InsecureRequestsPolicy::DoNotUpgrade,
                upgrade_insecure_navigations_set: Default::default(),
                has_trustworthy_ancestor_origin: false,
                network_partition_key: None,
            });
        assert_eq!(loads.start(&mut request), Ok(()));
        assert_eq!(request.url.url(), address);
        let loads = loads.loads();
        let load = &loads.running[&TEST_PIPELINE_ID];
        for left in load.addresses.iter().chain([&load.load_data.url]) {
            assert_eq!(left.as_str(), "https://a.example/");
        }
    }

    #[test]
    fn a_page_cannot_change_where_it_came_from() {
        let loads = GivenLoads::default();
        let address = ServoUrl::parse("http://a.example").unwrap();
        let load_data = LoadData::new_for_new_unrelated_webview(address);
        assert!(loads.origin(TEST_PIPELINE_ID).is_none());
        loads.give(TEST_PIPELINE_ID, &load_data);
        let may_be_at = |address: &str| {
            let origin = loads.origin(TEST_PIPELINE_ID).unwrap();
            is_from(&origin, &ServoUrl::parse(address).unwrap())
        };
        assert!(may_be_at("http://a.example/#a") && !may_be_at("https://a.example"));
        // The network has changed it to https.
        let answer = Metadata::default(ServoUrl::parse("https://a.example/a").unwrap());
        let answer = Ok(FetchMetadata::Unfiltered(answer));
        let answer = FetchResponseMsg::ProcessResponse(Default::default(), answer);
        assert!(loads.answered(TEST_PIPELINE_ID, &answer).is_none());
        for own in ["https://a.example/b?c#d", "about:blank", "data:,"] {
            assert!(may_be_at(own), "{own}");
        }
        for other in [
            "http://a.example/a",
            "https://a.example:8443/a",
            "https://www.a.example/a",
            "blob:https://www.a.example/1",
        ] {
            assert!(!may_be_at(other), "{other}");
        }
    }

    #[test]
    fn the_network_says_how_a_page_came() {
        let connection = |answers: Vec<Result<FetchMetadata, NetworkError>>| {
            let loads = GivenLoads::default();
            let address = ServoUrl::parse("https://a.example").unwrap();
            let load_data = LoadData::new_for_new_unrelated_webview(address);
            loads.give(TEST_PIPELINE_ID, &load_data);
            for answer in answers {
                let answer = FetchResponseMsg::ProcessResponse(Default::default(), answer);
                loads.answered(TEST_PIPELINE_ID, &answer);
            }
            let connection = loads.connection(TEST_PIPELINE_ID);
            loads.forget(TEST_PIPELINE_ID);
            assert_eq!(loads.connection(TEST_PIPELINE_ID), None);
            connection.map(|(url, connection)| (url.to_string(), connection))
        };
        let over = |address: &str, group: Option<NamedGroup>| {
            let mut answer = Metadata::default(ServoUrl::parse(address).unwrap());
            answer.tls_security_info = Some(TlsSecurityInfo {
                kea_group_name: group.map(ServoNamedGroup),
                ..Default::default()
            });
            answer
        };
        let page = |answer| vec![Ok(FetchMetadata::Unfiltered(answer))];
        let address = "https://a.example/";

        for (group, expected) in [
            (Some(NamedGroup::X25519MLKEM768), Connection::PostQuantum),
            (Some(NamedGroup::secp256r1MLKEM768), Connection::PostQuantum),
            (
                Some(NamedGroup::secp384r1MLKEM1024),
                Connection::PostQuantum,
            ),
            (Some(NamedGroup::X25519), Connection::Encrypted),
            (Some(NamedGroup::Unknown(0x6399)), Connection::Encrypted),
            (None, Connection::Encrypted),
        ] {
            let found = connection(page(over(address, group)));
            assert_eq!(found, Some((address.to_owned(), expected)), "{group:?}");
        }

        // Without encryption, or with a page that the browser made.
        let best = Some(NamedGroup::X25519MLKEM768);
        let plain = Metadata::default(ServoUrl::parse(address).unwrap());
        assert_eq!(connection(page(plain)), None);
        assert_eq!(connection(page(over("http://a.example/", best))), None);
        let error = Err(NetworkError::ConnectionFailure);
        assert_eq!(connection(vec![error]), None);
        // What is in a PDF is from the server.
        for (kind, is_shown) in [("application/zip", false), ("application/pdf", true)] {
            let mut unknown = over(address, best);
            let headers = answer(&[(CONTENT_TYPE, kind)]).metadata().headers.clone();
            unknown.headers = headers;
            assert_eq!(connection(page(unknown)).is_some(), is_shown, "{kind}");
        }

        // Only the last server counts.
        let mut redirect = over(address, best);
        redirect.location_url = Some(Ok(ServoUrl::parse("https://b.example/").unwrap()));
        assert_eq!(connection(page(redirect)), None);
    }

    #[test]
    fn long_rules_hold_nobody_up() {
        let numbers = || 0..100_000;
        let directives: String = numbers().map(|number| format!("a{number};")).collect();
        let policies: String = numbers().map(|number| format!("a{number},")).collect();
        for rules in [directives, policies] {
            let start = Instant::now();
            assert!(is_put(&[(RULES, &(rules + "sandbox"))]));
            assert!(start.elapsed() < Duration::from_secs(2));
        }
    }
}
