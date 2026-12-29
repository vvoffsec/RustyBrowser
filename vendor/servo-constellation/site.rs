/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The site that a page process belongs to, and what the process may do because of it.

use content_security_policy::sandboxing_directive::SandboxingFlagSet;
use net_traits::pub_domains::{reg_suffix, registered_domain_name};
use servo_constellation_traits::{LoadData, LoadOrigin};
use servo_url::{Host, ImmutableOrigin, ServoUrl};

/// Decided by the browser when it starts the process, and never changed. Nothing in it comes from
/// the process itself.
#[derive(Clone, Debug, Default, Eq, Hash, PartialEq)]
pub(crate) struct Site {
    /// The site that the process may load pages from.
    address: Option<Host>,
    /// The site whose cookies, storage and files the process may use. Sandboxed frames and pages
    /// without an address of their own have none.
    data: Option<Host>,
    /// Whether the process shows a file from this computer.
    is_file: bool,
}

impl Site {
    pub(crate) fn for_load(load_data: &LoadData) -> Self {
        let sandboxed = load_data
            .creation_sandboxing_flag_set
            .contains(SandboxingFlagSet::SANDBOXED_ORIGIN_BROWSING_CONTEXT_FLAG);
        let address = registered_domain_name(&load_data.url);
        let data = if sandboxed {
            None
        } else if is_blank_or_srcdoc(&load_data.url) {
            // These get the origin of the page that made them.
            match &load_data.load_origin {
                LoadOrigin::Script(origin) => site_of_origin(origin.immutable()),
                _ => None,
            }
        } else {
            address.clone()
        };
        Self {
            address,
            data,
            is_file: load_data.url.scheme() == "file",
        }
    }

    /// The site of a service worker.
    pub(crate) fn for_origin(origin: &ImmutableOrigin) -> Self {
        let host = site_of_origin(origin);
        Self {
            address: host.clone(),
            data: host,
            is_file: false,
        }
    }

    /// Whether the process may act as `origin`. An opaque origin has nothing of its own to protect.
    pub(crate) fn may_act_as(&self, origin: &ImmutableOrigin) -> bool {
        match origin {
            ImmutableOrigin::Tuple(..) => {
                self.data.is_some() && self.data == site_of_origin(origin)
            }
            ImmutableOrigin::Opaque(_) => self.is_file || !origin.is_file_origin(),
        }
    }

    /// Whether the process may use the data that is kept for `url`.
    pub(crate) fn may_use_data_of(&self, url: &ServoUrl) -> bool {
        registered_domain_name(url).is_none_or(|host| Some(host) == self.data)
    }

    /// Whether the process may use the cookies for `url`.
    /// Cookies are kept by host alone, so an address of any other kind would lead to them too.
    pub(crate) fn may_use_cookies_of(&self, url: &ServoUrl) -> bool {
        matches!(url.scheme(), "http" | "https" | "ws" | "wss") && self.may_use_data_of(url)
    }

    /// Whether the process may say that a request comes from the page at `url`.
    pub(crate) fn may_be_referrer(&self, url: &ServoUrl) -> bool {
        matches!(url.scheme(), "http" | "https")
            && (self.may_use_data_of(url) || self.may_show(url))
    }

    /// Whether the process may load `url` as a page, or say that its page has that address.
    pub(crate) fn may_show(&self, url: &ServoUrl) -> bool {
        if url.scheme() == "file" {
            return self.is_file;
        }
        registered_domain_name(url).is_none_or(|host| Some(host) == self.address)
    }

    /// The site whose data the process may use, if it has one.
    pub(crate) fn data(&self) -> Option<&Host> {
        self.data.as_ref()
    }

    pub(crate) fn is_file(&self) -> bool {
        self.is_file
    }

    /// Whether this is no site at all, such as that of a page made from a `data:` address.
    pub(crate) fn is_nobody(&self) -> bool {
        *self == Self::default()
    }
}

pub(crate) fn is_blank_or_srcdoc(url: &ServoUrl) -> bool {
    matches!(url.as_str(), "about:blank" | "about:srcdoc")
}

fn site_of_origin(origin: &ImmutableOrigin) -> Option<Host> {
    match origin {
        ImmutableOrigin::Tuple(_, Host::Domain(domain), _) => {
            Some(Host::Domain(reg_suffix(domain).to_owned()))
        }
        ImmutableOrigin::Tuple(_, address, _) => Some(address.clone()),
        ImmutableOrigin::Opaque(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use embedder_traits::resources::{self, Resource};
    use servo_url::MutableOrigin;

    use super::*;

    fn url(address: &str) -> ServoUrl {
        ServoUrl::parse(address).unwrap()
    }

    fn load(address: &str) -> LoadData {
        LoadData::new_for_new_unrelated_webview(url(address))
    }

    #[test]
    fn a_site_is_a_registered_domain() {
        let site = Site::for_load(&load("https://www.a.example/page"));
        for own in ["https://a.example", "https://shop.a.example", "about:blank"] {
            assert!(site.may_show(&url(own)), "{own}");
            assert!(site.may_use_data_of(&url(own)), "{own}");
            assert!(site.may_act_as(&url(own).origin()), "{own}");
        }
        for other in [
            "https://b.example",
            "https://a.example.org",
            "http://127.0.0.1",
        ] {
            assert!(!site.may_show(&url(other)), "{other}");
            assert!(!site.may_use_data_of(&url(other)), "{other}");
            assert!(!site.may_act_as(&url(other).origin()), "{other}");
        }
        assert!(!site.may_show(&url("file:///page")));
        assert!(!site.may_act_as(&url("file:///page").origin()));
    }

    #[test]
    fn cookies_are_only_for_web_addresses() {
        let site = Site::for_load(&load("https://www.a.example/page"));
        for own in ["https://a.example", "http://a.example", "wss://a.example"] {
            assert!(site.may_use_cookies_of(&url(own)), "{own}");
        }
        for other in [
            "https://b.example",
            "other://b.example",
            "other://a.example",
            "about:blank",
        ] {
            assert!(!site.may_use_cookies_of(&url(other)), "{other}");
        }
    }

    #[test]
    fn people_who_share_a_domain_are_apart() {
        let site = Site::for_load(&load("https://someone.github.io"));
        assert!(!site.may_show(&url("https://someone-else.github.io")));
        assert!(!site.may_use_data_of(&url("https://someone-else.github.io")));
    }

    #[test]
    fn the_list_of_shared_domains_is_current() {
        for (address, expected) in [
            // On the list for long.
            ("a.b.co.uk", "b.co.uk"),
            ("a.b.github.io", "b.github.io"),
            // Newer ones.
            ("a.b.netlify.app", "b.netlify.app"),
            ("a.b.pages.dev", "b.pages.dev"),
            ("a.b.vercel.app", "b.vercel.app"),
            ("a.b.webflow.io", "b.webflow.io"),
            // The shared domain itself.
            ("vercel.app", "vercel.app"),
            // `*.ck` is on the list, and `!www.ck`.
            ("a.b.c.ck", "b.c.ck"),
            ("a.www.ck", "www.ck"),
            // An international name.
            ("a.b.公司.cn", "b.xn--55qx5d.cn"),
            // Not shared.
            ("a.b.example.com", "example.com"),
        ] {
            let site = registered_domain_name(&url(&format!("https://{address}")));
            assert_eq!(site, Some(Host::Domain(expected.to_owned())), "{address}");
        }
    }

    /// A name that is written in another way than in addresses would never be found.
    #[test]
    fn shared_domains_are_written_as_in_addresses() {
        let list = resources::read_string(Resource::DomainList);
        for line in list.lines().filter(|line| !line.starts_with("//")) {
            let name = line.trim_start_matches("*.").trim_start_matches('!');
            assert_eq!(Host::parse(name).unwrap().to_string(), name);
        }
    }

    #[test]
    fn sandboxed_pages_have_no_data() {
        let mut sandboxed = load("https://a.example");
        sandboxed.creation_sandboxing_flag_set = SandboxingFlagSet::all();
        let site = Site::for_load(&sandboxed);
        assert!(site.may_show(&url("https://a.example")));
        assert!(!site.may_use_data_of(&url("https://a.example")));
        assert!(!site.may_act_as(&url("https://a.example").origin()));
        assert!(site.may_act_as(&ImmutableOrigin::new_opaque()));
        assert!(site.may_be_referrer(&url("https://a.example/page")));
        assert!(!site.may_be_referrer(&url("https://b.example/page")));
    }

    #[test]
    fn blank_pages_belong_to_the_page_that_made_them() {
        let mut blank = load("about:blank");
        let origin = MutableOrigin::new(url("https://a.example").origin());
        blank.load_origin = LoadOrigin::Script(origin.snapshot());
        let site = Site::for_load(&blank);
        assert!(site.may_use_data_of(&url("https://a.example")));
        assert!(!site.may_use_data_of(&url("https://b.example")));
    }
}
