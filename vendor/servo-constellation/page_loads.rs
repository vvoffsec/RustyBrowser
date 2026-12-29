/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Which page loads a process may start, and how a load changes when it moves to another site.

use headers::HeaderMapExt;
use http::Method;
use http::header::{
    AUTHORIZATION, CONTENT_ENCODING, CONTENT_LANGUAGE, CONTENT_LENGTH, CONTENT_LOCATION,
    CONTENT_TYPE,
};
use net_traits::response::ResponseInit;
use net_traits::{NetworkError, ReferrerPolicy};
use servo_base::id::PipelineId;
use servo_constellation_traits::{LoadData, LoadOrigin};
use servo_url::{ImmutableOrigin, MutableOrigin, ServoUrl};

use crate::site::{Site, is_blank_or_srcdoc};

/// Whether a page of `site` may start this load.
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
    // The result of a script is shown as the page that has this address.
    if load_data.js_eval_result.is_some()
        && !is_blank_or_srcdoc(&load_data.url)
        && !site.may_show(&load_data.url)
    {
        return Err("it would change a page of another site");
    }
    if load_data.url.scheme() == "file" && !site.is_file() {
        return Err("websites can't open local files");
    }
    Ok(())
}

/// Changes a load as the answer of the server asks, like the network code does for redirects
/// within a site: <https://fetch.spec.whatwg.org/#concept-http-redirect-fetch>.
pub(crate) fn follow(
    load_data: &mut LoadData,
    answer: &ResponseInit,
    location: ServoUrl,
) -> Result<(), NetworkError> {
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
    if let Some(body) = &mut load_data.data {
        if body.source_is_null() {
            return Err(NetworkError::ConnectionFailure);
        }
        body.extract_source();
    }
    load_data.headers.remove(AUTHORIZATION);

    let policy: ReferrerPolicy = answer.headers.typed_get::<headers::ReferrerPolicy>().into();
    if policy != ReferrerPolicy::EmptyString {
        load_data.referrer_policy = policy;
    }

    // From here on the request isn't only up to the page that started it, so it's no longer in
    // that page's name. If the page's own server sent it on, it still is.
    if let LoadOrigin::Script(origin) = &load_data.load_origin
        && *origin.immutable() != load_data.url.origin()
    {
        load_data.load_origin =
            LoadOrigin::Script(MutableOrigin::new(ImmutableOrigin::new_opaque()).snapshot());
    }

    load_data.url = location;
    load_data.container_document_encoding = None;
    Ok(())
}

#[cfg(test)]
mod tests {
    use http::{HeaderMap, HeaderValue};
    use servo_base::id::TEST_PIPELINE_ID;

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
        )
        .unwrap();
        assert_eq!(same_method.url, url("https://b.example"));
        assert_eq!(same_method.method, Method::POST);
        assert!(same_method.headers.contains_key(CONTENT_TYPE));
        assert!(!same_method.headers.contains_key(AUTHORIZATION));

        follow(
            &mut load_data,
            &redirect(302, HeaderMap::new()),
            url("https://b.example"),
        )
        .unwrap();
        assert_eq!(load_data.method, Method::GET);
        assert!(load_data.headers.is_empty());
    }

    #[test]
    fn only_the_first_server_speaks_for_the_page() {
        let is_named = |load_data: &LoadData| match &load_data.load_origin {
            LoadOrigin::Script(origin) => origin.immutable().is_tuple(),
            _ => panic!("the page started this load"),
        };
        let policy = HeaderMap::from_iter([(
            http::header::REFERRER_POLICY,
            HeaderValue::from_static("no-referrer"),
        )]);

        let mut own = load("https://a.example", "https://a.example/go");
        follow(
            &mut own,
            &redirect(302, policy),
            url("https://b.example/go"),
        )
        .unwrap();
        assert!(is_named(&own));
        assert_eq!(own.referrer_policy, ReferrerPolicy::NoReferrer);

        follow(
            &mut own,
            &redirect(302, HeaderMap::new()),
            url("https://c.example"),
        )
        .unwrap();
        assert!(!is_named(&own));
        assert_eq!(own.referrer_policy, ReferrerPolicy::NoReferrer);
    }
}
