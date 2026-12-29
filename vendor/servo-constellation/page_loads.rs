/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Which page loads a process may start, and how a load changes when it moves to another site.

use content_security_policy::sandboxing_directive::SandboxingFlagSet;
use headers::HeaderMapExt;
use http::Method;
use http::header::{
    AUTHORIZATION, CONTENT_ENCODING, CONTENT_LANGUAGE, CONTENT_LENGTH, CONTENT_LOCATION,
    CONTENT_TYPE,
};
use net::http_loader::determine_requests_referrer;
use net_traits::ReferrerPolicy;
use net_traits::pub_domains::registered_domain_name;
use net_traits::request::{InsecureRequestsPolicy, Referrer};
use net_traits::response::ResponseInit;
use servo_base::id::PipelineId;
use servo_constellation_traits::{LoadData, LoadOrigin};
use servo_url::ServoUrl;

use crate::gate::has_simple_type;
use crate::site::{Site, is_blank_or_srcdoc};

/// Whether a page of `site` may start this load. `owns` says whether the process has a page.
pub(crate) fn check_load(
    load_data: &LoadData,
    site: &Site,
    owns: &impl Fn(PipelineId) -> bool,
) -> Result<(), &'static str> {
    let LoadOrigin::Script(origin) = &load_data.load_origin else {
        return Err("only the browser itself can start this load");
    };
    if !site.may_act_as(origin.immutable()) {
        return Err("it's in the name of another site");
    }
    // The new page can end up in the process of this one, and get its origin.
    if !load_data.creator_pipeline_id.is_none_or(owns) {
        return Err("it's in the name of a page in another process");
    }
    if load_data.js_eval_result.is_some() && !may_replace(load_data, site) {
        return Err("it would change a page of another site");
    }
    if load_data.is_initial_about_blank && load_data.url.as_str() != "about:blank" {
        return Err("only a blank page can be the first one");
    }
    match load_data.url.scheme() {
        "file" if !site.is_file() => return Err("websites can't open local files"),
        // Honest pages run these themselves, and only load the result.
        "javascript" => return Err("a script isn't a page"),
        _ => {}
    }
    // The text would show at the address of another site.
    if load_data.crash.is_some() {
        return Err("only the browser itself can say that a page crashed");
    }
    check_request(load_data)
}

/// The result of a script is shown as the page that has the address of the load.
fn may_replace(load_data: &LoadData, site: &Site) -> bool {
    let url = &load_data.url;
    is_blank_or_srcdoc(url) ||
        site.may_act_as(&url.origin()) ||
        // A sandboxed page may change itself, but the result has to stay sandboxed.
        (is_sandboxed(load_data) && registered_domain_name(url).is_some() && site.may_show(url))
}

pub(crate) fn is_sandboxed(load_data: &LoadData) -> bool {
    load_data
        .creation_sandboxing_flag_set
        .contains(SandboxingFlagSet::SANDBOXED_ORIGIN_BROWSING_CONTEXT_FLAG)
}

/// Another site can get this request with its cookies, and without being asked first. So it has
/// to be one that a link or a form can send.
fn check_request(load_data: &LoadData) -> Result<(), &'static str> {
    let has_body = match load_data.method {
        Method::GET => false,
        Method::POST => true,
        _ => return Err("links and forms can't send this kind of request"),
    };
    if load_data.data.is_some() && !has_body {
        return Err("this kind of request has no content");
    }
    // The result of a script comes with its own type, and isn't sent anywhere.
    let is_sent = load_data.js_eval_result.is_none();
    let headers = &load_data.headers;
    if headers.len() > 1
        || headers.keys().any(|name| name != CONTENT_TYPE)
        || (is_sent && !has_simple_type(headers))
    {
        return Err("links and forms can't send these headers");
    }
    Ok(())
}

/// Takes out what only an honest mistake or a taken-over page can put into a load.
pub(crate) fn clean_load(
    load_data: &mut LoadData,
    site: &Site,
    still_exists: impl Fn(PipelineId) -> bool,
) {
    // The page that made it can have closed in the meantime. Without it, the new page gets a
    // process of its own if it can't be in that of the page around it.
    load_data.creator_pipeline_id = load_data.creator_pipeline_id.filter(|id| still_exists(*id));
    if let Referrer::Client(url) | Referrer::ReferrerUrl(url) = &load_data.referrer {
        let is_own = registered_domain_name(url).is_some()
            && (site.may_show(url) || site.may_use_data_of(url));
        if !is_own {
            load_data.referrer = Referrer::NoReferrer;
        }
    }
}

/// Leaves only as much of the referrer as the site that gets the load may see. The network code
/// does this too, but only after the process of that site has the load.
pub(crate) fn shorten_referrer(load_data: &mut LoadData) {
    if !matches!(load_data.url.scheme(), "http" | "https") {
        return;
    }
    let policy = match load_data.referrer_policy {
        ReferrerPolicy::EmptyString => load_data
            .policy_container
            .as_ref()
            .map(|container| container.get_referrer_policy())
            .unwrap_or_default(),
        policy => policy,
    };
    let mut target = load_data.url.clone();
    if load_data.inherited_insecure_requests_policy == Some(InsecureRequestsPolicy::Upgrade) {
        // If the network code doesn't use https after all, it takes the referrer out.
        let _ = target.as_mut_url().set_scheme("https");
    }
    load_data.referrer = match std::mem::replace(&mut load_data.referrer, Referrer::NoReferrer) {
        Referrer::NoReferrer => None,
        Referrer::Client(url) | Referrer::ReferrerUrl(url) => {
            determine_requests_referrer(policy, url, target)
        }
    }
    .map_or(Referrer::NoReferrer, Referrer::ReferrerUrl);
}

/// Changes the address of a load that brings a page back.
pub(crate) fn change_address(load_data: &mut LoadData, url: ServoUrl) {
    // The page can say that it has another address, but its text isn't what is there.
    if !load_data.url.is_equal_excluding_fragments(&url)
        && load_data.js_eval_result.take().is_some()
    {
        load_data.crash = None;
        load_data.headers.clear();
    }
    load_data.url = url;
}

/// Whether an entry of the history can give the page at `page` this address:
/// <https://html.spec.whatwg.org/multipage/#can-have-its-url-rewritten>.
pub(crate) fn may_have_address(page: &ServoUrl, address: &ServoUrl) -> bool {
    page.scheme() == address.scheme()
        && page.username() == address.username()
        && page.password() == address.password()
        && page.host() == address.host()
        && page.port() == address.port()
        && match page.scheme() {
            "http" | "https" => true,
            "file" => page.path() == address.path(),
            _ => page.is_equal_excluding_fragments(address),
        }
}

/// Changes a load as the answer of the server asks, like the network code does:
/// <https://fetch.spec.whatwg.org/#concept-http-redirect-fetch>.
pub(crate) fn follow(load_data: &mut LoadData, answer: &ResponseInit, location: ServoUrl) {
    let becomes_get = match answer.status_code {
        301 | 302 => load_data.method == Method::POST,
        303 => load_data.method != Method::GET && load_data.method != Method::HEAD,
        _ => false,
    };
    if becomes_get {
        load_data.method = Method::GET;
        load_data.data = None;
        for name in [
            CONTENT_ENCODING,
            CONTENT_LANGUAGE,
            CONTENT_LENGTH,
            CONTENT_LOCATION,
            CONTENT_TYPE,
        ] {
            load_data.headers.remove(name);
        }
    }
    load_data.headers.remove(AUTHORIZATION);

    // The server can only choose what the next one sees of what it was shown itself.
    shorten_referrer(load_data);
    let policy: ReferrerPolicy = answer.headers.typed_get::<headers::ReferrerPolicy>().into();
    if policy != ReferrerPolicy::EmptyString {
        load_data.referrer_policy = policy;
    }

    load_data.url = location;
    load_data.container_document_encoding = None;
    // These are for pages that don't come from a server.
    load_data.about_base_url = None;
    load_data.creator_pipeline_id = None;
    load_data.js_eval_result = None;
    load_data.srcdoc.clear();
    load_data.crash = None;
}

#[cfg(test)]
mod tests {
    use http::{HeaderMap, HeaderValue};
    use servo_base::id::TEST_PIPELINE_ID;
    use servo_url::{ImmutableOrigin, MutableOrigin};

    use super::*;

    fn url(address: &str) -> ServoUrl {
        ServoUrl::parse(address).unwrap()
    }

    /// A load of `address` that was started by a page at `from`.
    fn load(from: &str, address: &str) -> LoadData {
        let mut load_data = LoadData::new_for_new_unrelated_webview(url(address));
        let origin = MutableOrigin::new(url(from).origin()).snapshot();
        load_data.load_origin = LoadOrigin::Script(origin);
        load_data
    }

    fn redirect(status_code: u16, headers: HeaderMap) -> ResponseInit {
        ResponseInit {
            url: url("https://a.example/go"),
            headers,
            status_code,
            referrer: None,
            location_url: None,
        }
    }

    #[test]
    fn pages_only_start_loads_for_themselves() {
        let site = Site::for_load(&load("https://a.example", "https://a.example"));
        let check = |load_data: &LoadData| check_load(load_data, &site, &|_| false);

        assert_eq!(
            check(&load("https://www.a.example", "https://b.example")),
            Ok(())
        );
        assert!(check(&load("https://b.example", "https://b.example")).is_err());
        assert!(check(&load("https://a.example", "file:///secret")).is_err());
        assert!(
            check(&LoadData::new_for_new_unrelated_webview(url(
                "https://a.example"
            )))
            .is_err()
        );

        let mut other_page = load("https://a.example", "about:blank");
        other_page.creator_pipeline_id = Some(TEST_PIPELINE_ID);
        assert!(check(&other_page).is_err());

        let mut crash = load("https://a.example", "https://b.example");
        crash.crash = Some("text".to_owned());
        assert!(check(&crash).is_err());

        let mut script = load("https://a.example", "https://b.example");
        script.js_eval_result = Some("changed".to_owned());
        assert!(check(&script).is_err());
        script.url = url("https://a.example");
        assert_eq!(check(&script), Ok(()));
    }

    #[test]
    fn a_redirect_leaves_private_things_behind() {
        let mut load_data = load("https://a.example", "https://a.example/go");
        load_data.method = Method::POST;
        load_data.headers = HeaderMap::from_iter([
            (AUTHORIZATION, HeaderValue::from_static("secret")),
            (CONTENT_TYPE, HeaderValue::from_static("text/plain")),
        ]);

        let mut same_method = load_data.clone();
        follow(
            &mut same_method,
            &redirect(307, HeaderMap::new()),
            url("https://b.example"),
        );
        assert_eq!(same_method.url, url("https://b.example"));
        assert_eq!(same_method.method, Method::POST);
        assert!(same_method.headers.contains_key(CONTENT_TYPE));
        assert!(!same_method.headers.contains_key(AUTHORIZATION));

        follow(
            &mut load_data,
            &redirect(302, HeaderMap::new()),
            url("https://b.example"),
        );
        assert_eq!(load_data.method, Method::GET);
        assert!(load_data.headers.is_empty());
    }

    #[test]
    fn a_page_only_sends_what_a_form_can_send() {
        let site = Site::for_load(&load("https://a.example", "https://a.example"));
        let check = |load_data: &LoadData| check_load(load_data, &site, &|_| false);
        let with_type = |content_type| {
            let mut form = load("https://a.example", "https://b.example");
            form.method = Method::POST;
            form.headers
                .insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
            form
        };
        for form in [
            "application/x-www-form-urlencoded",
            "multipart/form-data; boundary=x",
            "text/plain",
        ] {
            assert_eq!(check(&with_type(form)), Ok(()));
        }
        assert!(check(&with_type("application/json")).is_err());

        let mut other_method = with_type("text/plain");
        other_method.method = Method::DELETE;
        assert!(check(&other_method).is_err());
        let mut other_header = with_type("text/plain");
        other_header
            .headers
            .insert(AUTHORIZATION, HeaderValue::from_static("made up"));
        assert!(check(&other_header).is_err());

        let mut two_types = with_type("text/plain");
        two_types
            .headers
            .append(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        assert!(check(&two_types).is_err());
    }

    #[test]
    fn a_page_cannot_ask_the_browser_to_break_its_rules() {
        let site = Site::for_load(&load("https://a.example", "https://a.example"));
        let check = |load_data: &LoadData| check_load(load_data, &site, &|_| false);
        let mut first = load("https://a.example", "https://b.example");
        first.is_initial_about_blank = true;
        assert!(check(&first).is_err());
        first.url = url("about:blank");
        assert_eq!(check(&first), Ok(()));
        assert!(check(&load("https://a.example", "javascript:1")).is_err());
    }

    #[test]
    fn a_script_result_only_replaces_pages_of_the_process() {
        let mut sandboxed = load("https://a.example", "https://a.example");
        sandboxed.creation_sandboxing_flag_set = SandboxingFlagSet::all();
        let site = Site::for_load(&sandboxed);
        let mut script = load("https://a.example", "https://a.example");
        script.load_origin =
            LoadOrigin::Script(MutableOrigin::new(ImmutableOrigin::new_opaque()).snapshot());
        script.js_eval_result = Some("changed".to_owned());

        // It has the address of the site, but not the right to its data.
        assert!(check_load(&script, &site, &|_| false).is_err());
        script.creation_sandboxing_flag_set = SandboxingFlagSet::all();
        assert_eq!(check_load(&script, &site, &|_| false), Ok(()));
        script.url = url("https://b.example");
        assert!(check_load(&script, &site, &|_| false).is_err());
        script.url = url("blob:https://b.example/1");
        assert!(check_load(&script, &site, &|_| false).is_err());
    }

    #[test]
    fn a_redirect_takes_nothing_of_the_first_page_along() {
        let mut load_data = load("https://a.example", "https://b.example/go");
        load_data.js_eval_result = Some("text".to_owned());
        load_data.srcdoc = "text".to_owned();
        load_data.crash = Some("text".to_owned());
        load_data.creator_pipeline_id = Some(TEST_PIPELINE_ID);
        load_data.referrer = Referrer::ReferrerUrl(url("https://a.example/private?1"));
        let any_address = HeaderMap::from_iter([(
            http::header::REFERRER_POLICY,
            HeaderValue::from_static("unsafe-url"),
        )]);
        follow(
            &mut load_data,
            &redirect(302, any_address),
            url("https://c.example"),
        );
        assert_eq!(load_data.js_eval_result, None);
        assert_eq!(load_data.srcdoc, "");
        assert_eq!(load_data.crash, None);
        assert_eq!(load_data.creator_pipeline_id, None);
        let Referrer::ReferrerUrl(referrer) = load_data.referrer else {
            panic!("expected an address");
        };
        assert_eq!(referrer, url("https://a.example"));
    }

    #[test]
    fn a_load_only_names_the_site_of_its_page() {
        let site = Site::for_load(&load("https://a.example", "https://a.example"));
        let referrer_after = |referrer: &str| {
            let mut load_data = load("https://a.example", "https://b.example");
            load_data.referrer = Referrer::Client(url(referrer));
            load_data.creator_pipeline_id = Some(TEST_PIPELINE_ID);
            clean_load(&mut load_data, &site, |_| false);
            // The page that made it has closed.
            assert_eq!(load_data.creator_pipeline_id, None);
            shorten_referrer(&mut load_data);
            load_data.referrer
        };
        assert_eq!(
            referrer_after("https://www.a.example/private"),
            Referrer::ReferrerUrl(url("https://www.a.example"))
        );
        for other in ["https://b.example/page", "foo://b.example/page"] {
            assert_eq!(referrer_after(other), Referrer::NoReferrer);
        }
    }

    #[test]
    fn the_history_only_changes_an_address_within_the_origin() {
        for (page, address, may) in [
            (
                "https://a.example/page",
                "https://a.example/other?a#b",
                true,
            ),
            ("https://a.example", "http://a.example", false),
            ("https://a.example", "https://www.a.example", false),
            ("https://a.example", "https://a.example:444", false),
            ("https://a.example", "https://b.example", false),
            ("https://a.example", "https://name@a.example", false),
            ("file:///page", "file:///page?a#b", true),
            ("file:///page", "file:///other", false),
            ("about:blank", "about:blank#part", true),
            ("about:blank", "about:srcdoc", false),
            ("data:text/html,a", "data:text/html,a#part", true),
            ("data:text/html,a", "data:text/html,b", false),
        ] {
            assert_eq!(
                may_have_address(&url(page), &url(address)),
                may,
                "{address}"
            );
        }
    }

    #[test]
    fn a_script_result_stays_at_its_address() {
        let mut script = load("https://a.example", "https://a.example/page");
        script.js_eval_result = Some("text".to_owned());
        change_address(&mut script, url("https://a.example/page#part"));
        assert!(script.js_eval_result.is_some());
        change_address(&mut script, url("https://a.example/other"));
        assert_eq!(script.js_eval_result, None);
        assert_eq!(script.url, url("https://a.example/other"));
    }
}
