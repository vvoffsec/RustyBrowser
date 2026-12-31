/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The site that a page process belongs to, and what the process may do because of it.

use content_security_policy::sandboxing_directive::SandboxingFlagSet;
use net::http_loader::is_name_too_long;
use net_traits::pub_domains::reg_suffix;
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
    /// The file on this computer that the process shows. It can't read any other.
    file: Option<ServoUrl>,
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
            file: file_address(&load_data.url),
        }
    }

    /// The site of a service worker.
    pub(crate) fn for_origin(origin: &ImmutableOrigin) -> Self {
        let host = site_of_origin(origin);
        Self {
            address: host.clone(),
            data: host,
            file: None,
        }
    }

    /// Whether the process may act as `origin`. Who has an opaque origin is up to
    /// `Claims::hold_origin`.
    pub(crate) fn may_act_as(&self, origin: &ImmutableOrigin) -> bool {
        match origin {
            ImmutableOrigin::Tuple(..) => {
                self.data.is_some()
                    && self.data == site_of_origin(origin)
                    && is_origin_of_a_page(origin)
            }
            ImmutableOrigin::Opaque(_) => self.file.is_some() || !origin.is_file_origin(),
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
        match url.scheme() {
            "file" => self.may_read_file(url),
            "http" | "https" | "about" | "blob" | "data" => {
                registered_domain_name(url).is_none_or(|host| Some(host) == self.address)
            }
            _ => false,
        }
    }

    pub(crate) fn may_read_file(&self, url: &ServoUrl) -> bool {
        self.file.is_some() && self.file == file_address(url)
    }

    /// The site whose data the process may use, if it has one.
    pub(crate) fn data(&self) -> Option<&Host> {
        self.data.as_ref()
    }

    /// Whether this is no site at all, such as that of a page made from a `data:` address.
    pub(crate) fn is_nobody(&self) -> bool {
        *self == Self::default()
    }
}

pub(crate) fn is_blank_or_srcdoc(url: &ServoUrl) -> bool {
    matches!(url.as_str(), "about:blank" | "about:srcdoc")
}

/// The address of a file, without what doesn't matter for finding it.
fn file_address(url: &ServoUrl) -> Option<ServoUrl> {
    let mut url = Some(url.clone()).filter(|url| url.scheme() == "file")?;
    url.as_mut_url().set_query(None);
    url.as_mut_url().set_fragment(None);
    Some(url)
}

/// The site of an address, unless it's one that has none.
pub(crate) fn registered_domain_name(url: &ServoUrl) -> Option<Host> {
    site_of_origin(&url.origin())
}

/// Whether an address that is written like `origin` has that origin too. A page process can put any
/// text into one. The host `b.example#.a.example` would look like one of `a.example` here, and like
/// `b.example` to those who read it as an address.
fn is_origin_of_a_page(origin: &ImmutableOrigin) -> bool {
    matches!(origin.scheme(), Some("http" | "https"))
        && ServoUrl::parse(&origin.ascii_serialization()).is_ok_and(|url| url.origin() == *origin)
}

pub(crate) fn site_of_origin(origin: &ImmutableOrigin) -> Option<Host> {
    match origin {
        // Nothing gets loaded from there, so it doesn't matter which others belong to its site.
        ImmutableOrigin::Tuple(_, name @ Host::Domain(domain), _) if is_name_too_long(domain) => {
            Some(name.clone())
        }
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
    fn a_file_reads_only_itself() {
        let site = Site::for_load(&load("file:///folder/page.html?a#b"));
        assert!(site.may_show(&url("file:///folder/page.html#c")));
        for other in [
            "file:///folder/other.html",
            "file:///folder/page.html/",
            "file:///folder/",
            "file://server/folder/page.html",
            "https://a.example",
        ] {
            assert!(!site.may_show(&url(other)), "{other}");
            assert!(!site.may_read_file(&url(other)), "{other}");
        }
    }

    /// The start of an address would look like the name of a site in the window title.
    #[test]
    fn pages_have_only_known_kinds_of_addresses() {
        let site = Site::for_load(&load("https://a.example"));
        assert!(site.may_show(&url("blob:https://a.example/1")));
        assert!(site.may_show(&url("data:text/html,")));
        for unknown in ["b.example:page", "wss://a.example", "javascript:0"] {
            assert!(!site.may_show(&url(unknown)), "{unknown}");
        }
    }

    #[test]
    fn an_origin_is_one_that_an_address_can_have() {
        let site = Site::for_load(&load("https://a.example"));
        let may_act_as = |scheme: &str, host: &str, port| {
            let host = Host::Domain(host.to_owned());
            site.may_act_as(&ImmutableOrigin::Tuple(scheme.to_owned(), host, port))
        };
        for own in [
            "https://a.example",
            "http://www.a.example.:0",
            "https://a_b.bücher.example:443",
            "http://localhost:8000",
            "http://127.0.0.1",
            "http://[::1]:8000",
        ] {
            assert!(
                Site::for_load(&load(own)).may_act_as(&url(own).origin()),
                "{own}"
            );
        }
        for host in [
            "b.example#.a.example",
            "b.example/#.a.example",
            "b.example/.a.example",
            "b.example\\.a.example",
            "b.example?.a.example",
            "b.example:80#.a.example",
            "b.example@www.a.example",
            "b example.a.example",
            "b\n.a.example",
            "B.a.example",
            "%62.a.example",
        ] {
            assert!(!may_act_as("https", host, 443), "{host}");
        }
        for scheme in ["", "ftp", "wss", "HTTPS", "https://b.example#", "x"] {
            assert!(!may_act_as(scheme, "a.example", 443), "{scheme}");
        }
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

    /// It would take minutes to look for the site of this one.
    #[test]
    fn a_name_that_is_too_long_is_a_site_of_its_own() {
        let address = url(&format!("https://{}a.example", "a.".repeat(100_000)));
        let start = std::time::Instant::now();
        assert!(!Site::for_load(&load("https://a.example")).may_show(&address));
        assert_eq!(
            registered_domain_name(&address),
            address.host().map(|host| host.to_owned())
        );
        assert!(start.elapsed().as_secs() < 5);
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
