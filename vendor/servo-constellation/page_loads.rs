/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Which page loads a process may start, and how a load changes when it moves to another site.

use std::collections::HashSet;
use std::sync::Arc;

use content_security_policy::sandboxing_directive::SandboxingFlagSet;
use content_security_policy::{
    CheckResult, CspList, Destination, Initiator, NavigationCheckType, Origin, ParserMetadata,
    Policy, PolicyDisposition, Request,
};
use headers::HeaderMapExt;
use http::header::{
    AUTHORIZATION, CONTENT_ENCODING, CONTENT_LANGUAGE, CONTENT_LENGTH, CONTENT_LOCATION,
    CONTENT_TYPE,
};
use http::{HeaderMap, Method};
use net::http_loader::determine_requests_referrer;
use net_traits::ReferrerPolicy;
use net_traits::policy_container::PolicyContainer;
use net_traits::request::{InsecureRequestsPolicy, Referrer};
use net_traits::response::ResponseInit;
use servo_base::id::PipelineId;
use servo_constellation_traits::{LoadData, LoadOrigin};
use servo_url::{ImmutableOrigin, ServoUrl};

use crate::gate::has_simple_type;
use crate::site::{Site, is_blank_or_srcdoc, registered_domain_name};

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
        "file" if !site.may_read_file(&load_data.url) => {
            return Err("pages can't open other local files");
        }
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

/// Whether a load names only origins that the browser knows pages of the process by. The site alone
/// isn't enough, because a page that came without encryption belongs to the same one as the
/// encrypted pages next to it.
///
/// `is_page` says whether a page of the process has an origin, and `is_source` whether one came from
/// there, even if it's in a sandbox now.
pub(crate) fn check_origins(
    load_data: &LoadData,
    is_page: impl Fn(&ImmutableOrigin) -> bool,
    is_source: impl Fn(&ImmutableOrigin) -> bool,
) -> Result<(), &'static str> {
    if let LoadOrigin::Script(origin) = &load_data.load_origin
        && origin.immutable().is_tuple()
        && !is_page(origin.immutable())
    {
        return Err("it's in the name of a page that the process doesn't have");
    }
    // The new page gets the address of the one that it replaces.
    let address = load_data.url.origin();
    if load_data.js_eval_result.is_some() && address.is_tuple() && !is_source(&address) {
        return Err("it has the address of a page that the process doesn't have");
    }
    Ok(())
}

/// The result of a script is shown as the page that has the address of the load.
fn may_replace(load_data: &LoadData, site: &Site) -> bool {
    let url = &load_data.url;
    let has_own_origin = matches!(&load_data.load_origin, LoadOrigin::Script(origin) if !origin.immutable().is_tuple());
    is_blank_or_srcdoc(url) ||
        // The new page gets the origin of the address, so the old one has to have it too.
        (site.may_act_as(&url.origin()) && !(has_own_origin && url.origin().is_tuple())) ||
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

/// Takes out what only an honest mistake or a taken-over page can put into a load. `is_chosen`
/// says whether the person has just chosen something in a page of the process, and is only asked if
/// the page says so, or if it loads itself again.
pub(crate) fn clean_load(
    load_data: &mut LoadData,
    site: &Site,
    is_chosen: impl FnOnce() -> bool,
    still_exists: impl Fn(PipelineId) -> bool,
) {
    // The page that made it can have closed in the meantime. Without it, the new page gets a
    // process of its own if it can't be in that of the page around it.
    load_data.creator_pipeline_id = load_data.creator_pipeline_id.filter(|id| still_exists(*id));
    let says_so = load_data.has_transient_activation || load_data.reload_navigation;
    load_data.has_transient_activation = says_so && is_chosen();
    // The new page gets this origin, so another site can't know its rules.
    if !site.may_act_as(&load_data.url.origin()) {
        load_data.blob_policy = None;
    }
    // Otherwise a page could give a file of another origin a name that makes it dangerous.
    if let LoadOrigin::Script(origin) = &load_data.load_origin
        && !matches!(load_data.url.scheme(), "blob" | "data")
        && load_data.url.origin() != *origin.immutable()
    {
        load_data.download = None;
    }
    if let Referrer::Client(url) | Referrer::ReferrerUrl(url) = &load_data.referrer {
        let is_own = registered_domain_name(url).is_some()
            && (site.may_show(url) || site.may_use_data_of(url));
        if !is_own {
            load_data.referrer = Referrer::NoReferrer;
        }
    }
}

/// Takes out what belongs to pages of another kind than the new one.
pub(crate) fn keep_what_fits(load_data: &mut LoadData) {
    if is_blank_or_srcdoc(&load_data.url) {
        return;
    }
    load_data.about_base_url = None;
}

/// Leaves only as much of the address of a new frame as the page around it needs for its rules.
pub(crate) fn keep_what_rules_ask_for(url: &mut ServoUrl) {
    let url = url.as_mut_url();
    url.set_query(None);
    url.set_fragment(None);
    match url.scheme() {
        "http" | "https" => {
            url.set_path("");
            let _ = url.set_username("");
            let _ = url.set_password(None);
        }
        // The rules only ask for the scheme of these.
        "data" => url.set_path(","),
        "blob" => url.set_path("null/"),
        _ => {}
    }
}

/// Leaves only as much of the referrer as the site that gets the load may see. The network code
/// does this too, but only after the process of that site has the load.
pub(crate) fn shorten_referrer(load_data: &mut LoadData) {
    match load_data.url.scheme() {
        "http" | "https" => {}
        // These have a process of their own, and no use for it.
        "data" => return load_data.referrer = Referrer::NoReferrer,
        _ => return,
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

/// Adds the rules of the page around a frame to a load for the frame. They say which pages may be in
/// it. Where a form may go is up to the page that sends it. If that page around the frame starts the
/// load itself, `around` is `None`.
pub(crate) fn add_rules_around(load_data: &mut LoadData, around: Option<&PolicyContainer>) {
    if is_blank_or_srcdoc(&load_data.url) || load_data.js_eval_result.is_some() {
        return;
    }
    let mut rules = load_data
        .policy_container
        .as_deref()
        .cloned()
        .unwrap_or_default();
    // The new page gets these itself, so all of them have to stay. The page code knows who made a
    // `blob:` page, except in a sandbox.
    let is_inherited = match load_data.url.scheme() {
        "data" => true,
        "blob" => around.is_none(),
        _ => false,
    };
    let (around, sender) = match around {
        Some(around) => (&around.csp_list, &rules.csp_list),
        None => (&rules.csp_list, &None),
    };
    let mut policies = vec![];
    // A page that loads again already has the rules around it.
    let mut known = HashSet::new();
    for (list, is_for_forms) in [(around, false), (sender, true)] {
        for mut policy in list.iter().flat_map(|list| list.0.clone()) {
            policy.directive_set.retain(|directive| {
                is_inherited || (directive.name == "form-action") == is_for_forms
            });
            let is_enforced = policy.disposition == PolicyDisposition::Enforce;
            if !known.insert((is_enforced, policy.to_string())) {
                continue;
            }
            if is_inherited && is_for_forms {
                allow_data_in_frames(&mut policy);
            }
            policies.push(policy);
        }
    }
    rules.csp_list = Some(CspList(policies));
    load_data.policy_container = Some(Arc::new(rules));
}

/// What a page says about the frames in it isn't about the `data:` page that takes its place. But
/// that one inherits the rules, and the network code checks its own address against them too.
fn allow_data_in_frames(policy: &mut Policy) {
    let rules = &mut policy.directive_set;
    let rule = ["frame-src", "child-src", "default-src"]
        .iter()
        .find_map(|name| rules.iter().find(|rule| rule.name == *name));
    let Some(mut rule) = rule.cloned() else {
        return;
    };
    if !rule.value.iter().any(|source| source == "data:") {
        rule.name = "frame-src".to_owned();
        rule.value.push("data:".to_owned());
        rules.retain(|rule| rule.name != "frame-src");
        rules.push(rule);
    }
}

/// If this load is a form, whether the page that sends it lets it go to `location` too.
/// <https://w3c.github.io/webappsec-csp/#directive-form-action>
pub(crate) fn form_may_go_to(load_data: &LoadData, location: &ServoUrl) -> bool {
    let policy_container = load_data.policy_container.as_deref();
    let Some(csp_list) = policy_container.and_then(|container| container.csp_list.as_ref()) else {
        return true;
    };
    let mut request = Request {
        url: load_data.url.clone().into_url(),
        current_url: location.clone().into_url(),
        origin: match &load_data.load_origin {
            LoadOrigin::Script(origin) => origin.immutable().clone().into_url_origin(),
            _ => Origin::new_opaque(),
        },
        redirect_count: 1,
        destination: Destination::None,
        initiator: Initiator::None,
        nonce: String::new(),
        integrity_metadata: String::new(),
        parser_metadata: ParserMetadata::None,
    };
    let kind = NavigationCheckType::FormSubmission;
    let (result, _) = csp_list.should_navigation_request_be_blocked(&mut request, kind, |_| None);
    result == CheckResult::Allowed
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

/// Loading a page again must not send its form again, and what the form held is gone after the first
/// load. The server would wait for it, and the tab with it.
pub(crate) fn take_out_form(load_data: &mut LoadData) {
    if load_data.method != Method::GET {
        load_data.method = Method::GET;
        load_data.headers = HeaderMap::new();
        load_data.data = None;
    }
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

/// Whether an address doesn't claim another host, port or scheme than those of this origin.
pub(crate) fn is_from(origin: &ImmutableOrigin, address: &ServoUrl) -> bool {
    let claimed = address.origin();
    !claimed.is_tuple() || claimed == *origin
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
    // These are for pages that don't come from a server.
    load_data.about_base_url = None;
    load_data.creator_pipeline_id = None;
    load_data.js_eval_result = None;
    load_data.srcdoc.clear();
    load_data.crash = None;
}

#[cfg(test)]
mod tests {
    use content_security_policy::{PolicyDisposition, PolicySource};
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
        // The server can have put a page of the site into a sandbox.
        let own_origin = MutableOrigin::new(ImmutableOrigin::new_opaque()).snapshot();
        script.load_origin = LoadOrigin::Script(own_origin);
        assert!(check(&script).is_err());
        script.url = url("data:text/html,");
        assert_eq!(check(&script), Ok(()));
    }

    #[test]
    fn a_form_in_a_frame_follows_the_rules_of_two_pages() {
        let rules = |text| {
            let csp_list = CspList::parse(text, PolicySource::Header, PolicyDisposition::Enforce);
            PolicyContainer {
                csp_list: Some(csp_list),
                ..Default::default()
            }
        };
        let names = |load_data: &LoadData| {
            let rules = load_data.policy_container.clone().unwrap().csp_list.clone();
            let policies = rules.unwrap().0;
            let names = policies.iter().flat_map(|policy| &policy.directive_set);
            names
                .map(|directive| directive.to_string())
                .collect::<Vec<_>>()
        };
        let around = rules("frame-src https://a.example; form-action https://b.example");
        let form = || {
            let mut form = load("https://a.example", "https://a.example");
            form.policy_container = Some(Arc::new(rules("form-action https://a.example")));
            form
        };

        let mut relayed = form();
        add_rules_around(&mut relayed, Some(&around));
        assert_eq!(
            names(&relayed),
            [
                "frame-src https://a.example",
                "form-action https://a.example"
            ]
        );
        assert!(form_may_go_to(&relayed, &url("https://a.example/next")));
        assert!(!form_may_go_to(&relayed, &url("https://b.example")));

        let mut own = load("https://a.example", "https://a.example");
        own.policy_container = Some(Arc::new(around.clone()));
        add_rules_around(&mut own, None);
        assert_eq!(names(&own), ["frame-src https://a.example"]);
        assert!(form_may_go_to(&own, &url("https://b.example")));

        // A blank page inherits all rules of the page that opens it.
        let mut blank = load("https://a.example", "about:blank");
        blank.policy_container = Some(Arc::new(around.clone()));
        add_rules_around(&mut blank, None);
        assert_eq!(names(&blank).len(), 2);

        // So does a `data:` page, and it can be in a process that knows no other page.
        let mut data = load("https://a.example", "data:text/html,");
        data.policy_container = Some(Arc::new(around.clone()));
        add_rules_around(&mut data, None);
        assert_eq!(names(&data).len(), 2);
        data.policy_container = Some(Arc::new(rules("script-src 'none'")));
        add_rules_around(&mut data, Some(&around));
        assert!(names(&data).contains(&"script-src 'none'".to_owned()));

        // Loading it again adds nothing.
        let before = names(&data);
        add_rules_around(&mut data, Some(&around));
        assert_eq!(names(&data), before);

        // What a page says about its frames doesn't stop the page that takes its place.
        data.policy_container = Some(Arc::new(rules("default-src 'none'; img-src *")));
        add_rules_around(&mut data, Some(&PolicyContainer::default()));
        assert_eq!(
            names(&data),
            ["default-src 'none'", "img-src *", "frame-src 'none' data:"]
        );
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
    fn a_load_only_names_origins_that_the_process_has() {
        let own = url("http://a.example").origin();
        let sandboxed = url("http://www.a.example").origin();
        let check = |load_data: &LoadData| {
            let is_source = |origin: &ImmutableOrigin| [&own, &sandboxed].contains(&origin);
            check_origins(load_data, |origin| *origin == own, is_source)
        };
        for address in ["about:blank", "about:srcdoc", "https://b.example"] {
            assert_eq!(check(&load("http://a.example", address)), Ok(()));
            for other in [
                "https://a.example",
                "http://www.a.example",
                "http://a.example:81",
            ] {
                assert!(check(&load(other, address)).is_err(), "{other}");
            }
        }
        let script = |address| {
            let mut script = load("http://a.example", address);
            script.js_eval_result = Some("changed".to_owned());
            check(&script)
        };
        for address in ["about:blank", "http://a.example/1", "http://www.a.example"] {
            assert_eq!(script(address), Ok(()));
        }
        assert!(script("https://a.example/1").is_err());
        assert!(script("blob:https://a.example/1").is_err());

        let mut nobody = load("https://a.example", "about:blank");
        nobody.load_origin =
            LoadOrigin::Script(MutableOrigin::new(ImmutableOrigin::new_opaque()).snapshot());
        assert_eq!(check(&nobody), Ok(()));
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
    fn only_a_page_without_an_address_gets_a_base_address() {
        let kept = |from: &str, address: &str| {
            let mut load_data = load(from, address);
            load_data.about_base_url = Some(url(from));
            keep_what_fits(&mut load_data);
            load_data.about_base_url.is_some()
        };
        let page = "https://a.example/page";
        assert!(kept(page, "about:srcdoc"));
        for other in [
            "https://a.example/frame",
            "https://b.example",
            "data:text/html,",
        ] {
            assert!(!kept(page, other), "{other}");
        }
    }

    #[test]
    fn the_page_around_a_frame_only_hears_what_its_rules_ask_for() {
        for (address, shown) in [
            (
                "https://me:secret@a.example:81/secret?secret#secret",
                "https://a.example:81/",
            ),
            ("data:text/html,secret?secret#secret", "data:,"),
            ("blob:https://a.example/secret#secret", "blob:null/"),
            ("about:srcdoc", "about:srcdoc"),
        ] {
            let mut url = url(address);
            keep_what_rules_ask_for(&mut url);
            assert_eq!(url.as_str(), shown);
        }
    }

    #[test]
    fn a_load_only_names_the_site_of_its_page() {
        let site = Site::for_load(&load("https://a.example", "https://a.example"));
        let referrer_after = |referrer: &str| {
            let mut load_data = load("https://a.example", "https://b.example");
            load_data.referrer = Referrer::Client(url(referrer));
            load_data.creator_pipeline_id = Some(TEST_PIPELINE_ID);
            clean_load(&mut load_data, &site, || false, |_| false);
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
    fn a_page_made_of_data_does_not_hear_where_it_was_opened() {
        let mut load_data = load("https://a.example", "data:text/html,text");
        load_data.referrer = Referrer::Client(url("https://a.example/private"));
        shorten_referrer(&mut load_data);
        assert_eq!(load_data.referrer, Referrer::NoReferrer);
    }

    #[test]
    fn a_page_cannot_name_the_files_of_others() {
        let site = Site::for_load(&load("https://a.example", "https://a.example"));
        for (address, may) in [
            ("https://a.example/file", true),
            ("data:,file", true),
            ("blob:https://a.example/file", true),
            ("https://www.a.example/file", false),
            ("https://b.example/file", false),
        ] {
            let mut load_data = load("https://a.example", address);
            load_data.download = Some("setup.exe".into());
            clean_load(&mut load_data, &site, || true, |_| true);
            assert_eq!(load_data.download.is_some(), may, "{address}");
        }
    }

    #[test]
    fn a_page_cannot_make_up_a_click() {
        let site = Site::for_load(&load("https://a.example", "https://a.example"));
        for (says_so, reloads, is_true) in [
            (true, false, true),
            (true, false, false),
            (false, false, true),
            (false, true, true),
            (false, true, false),
        ] {
            let mut load_data = load("https://a.example", "https://b.example");
            load_data.has_transient_activation = says_so;
            load_data.reload_navigation = reloads;
            let mut is_asked = false;
            let is_chosen = || {
                is_asked = true;
                is_true
            };
            clean_load(&mut load_data, &site, is_chosen, |_| true);
            // Asking uses it up.
            assert_eq!(is_asked, says_so || reloads);
            assert_eq!(load_data.has_transient_activation, is_asked && is_true);
        }
    }

    #[test]
    fn a_page_cannot_make_up_the_rules_of_another_site() {
        for (from, address, is_kept) in [
            ("https://a.example", "blob:https://a.example/1", true),
            ("https://a.example", "blob:https://b.example/1", false),
            ("https://a.example", "blob:null/1", true),
        ] {
            let mut load_data = load(from, address);
            load_data.blob_policy = Some(Default::default());
            let site = Site::for_origin(&url(from).origin());
            clean_load(&mut load_data, &site, || false, |_| true);
            assert_eq!(load_data.blob_policy.is_some(), is_kept, "{address}");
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
