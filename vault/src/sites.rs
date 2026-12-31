//! Decides which saved logins and passkeys may be offered on a page.
//!
//! This is the main defence against phishing, so when in doubt the answer is no. People overlook
//! a wrong letter in an address, but this code compares every one of them. Pages and saved
//! addresses are read by the same code, so that both always mean the same host.

use url::{Host, Url, quirks};

use crate::model::{About, Address, Matching};
use crate::{Error, Result};

/// The longest name that the domain name system allows, and the longest part between two dots.
const LONGEST_HOST: usize = 253;
const LONGEST_LABEL: usize = 63;
/// The longest address that is read, in bytes. Reading much longer names takes seconds.
pub const LONGEST_ADDRESS: usize = 2_000;
/// How many letters of a user name are shown. Nearly all email addresses are shorter.
const LONGEST_NAME: usize = 64;
/// A login for more other websites than this never gets a new password, because a question can't
/// show them all.
const MOST_OTHER_SITES: usize = 5;

/// Endings for names inside a home or a computer. Nobody hands out names there, so there are no
/// registrable domains, even though `home.arpa` is on the Public Suffix List.
const LOCAL_ENDINGS: &[&str] = &["localhost", "local", "internal", "home.arpa"];

/// Websites that belong to the same organization. A login for one of them is offered on the others
/// after asking. Only add websites that certainly belong together, as registrable domains.
const RELATED: &[&[&str]] = &[
    &["google.com", "youtube.com"],
    &[
        "microsoft.com",
        "live.com",
        "office.com",
        "outlook.com",
        "microsoftonline.com",
    ],
    &["apple.com", "icloud.com"],
    &["facebook.com", "messenger.com"],
    // Not amazon.com.be: com.be isn't on the Public Suffix List, so it would mean all of com.be.
    &[
        "amazon.com",
        "amazon.ae",
        "amazon.ca",
        "amazon.co.jp",
        "amazon.co.uk",
        "amazon.co.za",
        "amazon.com.au",
        "amazon.com.br",
        "amazon.com.mx",
        "amazon.com.tr",
        "amazon.de",
        "amazon.eg",
        "amazon.es",
        "amazon.fr",
        "amazon.ie",
        "amazon.in",
        "amazon.it",
        "amazon.nl",
        "amazon.pl",
        "amazon.sa",
        "amazon.se",
        "amazon.sg",
    ],
];

/// Where a page or a saved address is.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Place {
    https: bool,
    /// In lower case and punycode, without a port. IPv6 addresses are in brackets.
    host: String,
    port: u16,
    /// The registrable domain, or the host if it has none.
    site: String,
    /// The host has no registrable domain: an IP address, a name without dots, one whose ending
    /// isn't on the Public Suffix List, such as `nas.local`, or a public suffix such as `github.io`.
    only_exact: bool,
}

impl Place {
    fn parse(address: &str) -> Option<Self> {
        // The URL parser would quietly drop some of these letters.
        if address.len() > LONGEST_ADDRESS || address.chars().any(char::is_control) {
            return None;
        }
        let url = Url::parse(address).ok()?;
        let https = match url.scheme() {
            "https" => true,
            "http" => false,
            _ => return None,
        };
        // In `https://example.com@evil.net`, the name in front is there to mislead.
        if !url.username().is_empty() || url.password().is_some() {
            return None;
        }
        let host = url.host()?;
        let registrable = match host {
            Host::Domain(name) if !is_ordinary_name(name) => return None,
            Host::Domain(name) => registrable_domain(name),
            Host::Ipv4(_) | Host::Ipv6(_) => None,
        };
        let host = host.to_string();
        Some(Self {
            https,
            port: url.port_or_known_default()?,
            site: registrable.unwrap_or(&host).to_owned(),
            only_exact: registrable.is_none(),
            host,
        })
    }

    fn has_default_port(&self) -> bool {
        self.port == if self.https { 443 } else { 80 }
    }

    /// The default ports of http and https count as the same, for websites that moved to https.
    fn same_host_and_port(&self, other: &Self) -> bool {
        self.host == other.host
            && (self.port == other.port || self.has_default_port() && other.has_default_port())
    }

    /// Ports don't matter within a registrable domain. Any subdomain is trusted there already, so
    /// being strict about ports would protect nothing, and browsers share cookies between ports
    /// too. Without a registrable domain they do matter: on `localhost` or a home server, each
    /// port is often a different program.
    fn same_site(&self, other: &Self) -> bool {
        if self.only_exact || other.only_exact {
            self.same_host_and_port(other)
        } else {
            self.site == other.site
        }
    }

    /// Whether this address of a login is for the page.
    fn covers(&self, page: &Self, matching: Matching) -> bool {
        // Anyone on the same network can read and change what goes over http.
        (page.https || !self.https)
            && match matching {
                Matching::WholeSite => self.same_site(page),
                Matching::ExactHost => self.same_host_and_port(page),
                Matching::Never => false,
            }
    }
}

/// Whether this looks like the address of a website, but isn't read here. A more forgiving program
/// may still find a website in it, and another one than a person would. So it must never be repaired.
pub fn is_unreadable(address: &str) -> bool {
    // Browsers drop these wherever they are.
    let letters = address.chars().filter(|it| !it.is_control() && *it != ' ');
    let start: String = letters.take("https:".len()).collect();
    let start = start.to_ascii_lowercase();
    (start.starts_with("http:") || start == "https:") && Place::parse(address).is_none()
}

/// `None` if the ending isn't really on the Public Suffix List. For those, the library would take
/// the last two parts of any name.
fn registrable_domain(name: &str) -> Option<&str> {
    let is_local = LOCAL_ENDINGS.iter().any(|ending| is_within(name, ending));
    let is_listed = psl::suffix(name.as_bytes()).is_some_and(|ending| ending.is_known());
    if is_local || !is_listed {
        return None;
    }
    psl::domain_str(name)
}

/// Refuses names that can't be in the domain name system, and those with a dot at the end.
fn is_ordinary_name(name: &str) -> bool {
    name.len() <= LONGEST_HOST
        && name.split('.').all(|label| {
            (1..=LONGEST_LABEL).contains(&label.len())
                && label
                    .bytes()
                    .all(|byte| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_'))
        })
}

/// The part of a page that wants a login or a passkey.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Page(Place);

impl Page {
    /// Takes the origin of the tab, those of the frames inside each other, and last that of the
    /// frame that asks. All must be of one site: the person can't see where a frame is from, and
    /// one in between could cover or move the frames inside it.
    pub fn parse(origins: &[String]) -> Result<Self> {
        let (own, around) = origins
            .split_last()
            .ok_or(Error::Refused("nobody is asking"))?;
        let own = parse_origin(own)?;
        for origin in around {
            let other = parse_origin(origin)?;
            if own.https != other.https || !own.same_site(&other) {
                return Err(Error::Refused("a frame is from another site"));
            }
        }
        Ok(Self(own))
    }

    /// The website that a saved sign-in is for.
    pub fn of_site(origin: &str) -> Result<Self> {
        parse_origin(origin).map(Self)
    }

    /// Always written the same way, such as `https://example.com` for `HTTPS://EXAMPLE.com:443/`.
    pub fn origin(&self) -> String {
        let Place { host, port, .. } = &self.0;
        let scheme = if self.0.https { "https" } else { "http" };
        if self.0.has_default_port() {
            format!("{scheme}://{host}")
        } else {
            format!("{scheme}://{host}:{port}")
        }
    }
}

fn parse_origin(origin: &str) -> Result<Place> {
    let is_bare = Url::parse(origin)
        .is_ok_and(|url| url.path() == "/" && url.query().is_none() && url.fragment().is_none());
    Place::parse(origin)
        .filter(|_| is_bare)
        .ok_or(Error::Refused("not the origin of a web page"))
}

/// The registrable domain of the page, such as `example.co.uk`, or the whole host if there is none.
/// All ports are the same here, as they are for cookies, and whoever has a server can use them all.
/// What is about logins goes by [`website`].
pub fn site(page: &Page) -> &str {
    &page.0.site
}

/// The website of the page, as [`fits`] sees it: a login for one website is never named on another,
/// except for those of the same organization. So without a registrable domain, the port is a part of
/// it, such as in `nas.local:5000`.
pub fn website(page: &Page) -> String {
    let Place {
        site,
        port,
        only_exact,
        ..
    } = &page.0;
    if *only_exact && !matches!(port, 80 | 443) {
        format!("{site}:{port}")
    } else {
        site.clone()
    }
}

pub fn is_https(page: &Page) -> bool {
    page.0.https
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fit {
    /// The login is for this website.
    Yes,
    /// The login is for another website of the same organization, and the person allowed it here.
    /// That was about filling it in, not about changing it.
    Approved,
    /// The login is for another website of the same organization. If the person allows it on this
    /// one, add the site given here, which is the page's, to the login's `approved_sites`.
    AskFirst(String),
    No,
}

/// Whether a login may be offered on a page. Passkeys never fit here, see [`rp_id_allowed`].
pub fn fits(page: &Page, about: &About) -> Fit {
    let About::Login {
        addresses,
        approved_sites,
        ..
    } = about
    else {
        return Fit::No;
    };
    let page = &page.0;
    let mut related = false;
    let mut matches = false;
    for address in addresses {
        let saved = Place::parse(&address.url);
        if address.matching == Matching::Never {
            if rules_out(saved.as_ref(), page) {
                return Fit::No;
            }
            continue;
        }
        let Some(saved) = saved else { continue };
        matches |= saved.covers(page, address.matching);
        related |= address.matching == Matching::WholeSite
            && page.https
            && are_related(&saved.site, &page.site);
    }
    if matches {
        Fit::Yes
    } else if related && approved_sites.contains(&page.site) {
        Fit::Approved
    } else if related {
        Fit::AskFirst(page.site.clone())
    } else {
        Fit::No
    }
}

/// The other websites of its organization that a login is for, if that's the only reason why it's
/// offered on this page.
pub fn related_sites(page: &Page, about: &About) -> Vec<String> {
    let (About::Login { addresses, .. }, Fit::Approved | Fit::AskFirst(_)) =
        (about, fits(page, about))
    else {
        return Vec::new();
    };
    (places(addresses).map(|place| place.site))
        .filter(|site| are_related(site, &page.0.site))
        .collect()
}

/// Where the addresses of a login lead, without those that never fit any page.
fn places(addresses: &[Address]) -> impl Iterator<Item = Place> {
    (addresses.iter())
        .filter(|address| address.matching != Matching::Never)
        .filter_map(|address| Place::parse(&address.url))
}

/// The address of a login that is for exactly the host of the page.
pub fn address_here(page: &Page, addresses: &[Address]) -> Option<Shown> {
    places(addresses)
        .find(|place| place.covers(&page.0, Matching::ExactHost))
        .map(|place| display(&Page(place)))
}

/// All websites besides the page's that a login is for. `None` if the login can't get a new
/// password on this page: there are too many to show, one of them can't be read, or one needs http,
/// where [`upgrade`] would end the login.
pub fn other_sites(page: &Page, addresses: &[Address], approved: &[String]) -> Option<Vec<Shown>> {
    let is_active = |address: &&Address| address.matching != Matching::Never;
    if (addresses.iter().filter(is_active)).any(|address| is_unreadable(&address.url)) {
        return None;
    }
    let approved = (approved.iter()).filter_map(|site| Place::parse(&format!("https://{site}")));
    let elsewhere = places(addresses)
        .filter(|place| !place.covers(&page.0, Matching::WholeSite))
        .chain(approved);
    let mut others = Vec::new();
    for place in elsewhere {
        if page.0.https && !place.https {
            return None;
        }
        let shown = display(&Page(place));
        if !others.contains(&shown) {
            others.push(shown);
        }
        if others.len() > MOST_OTHER_SITES {
            return None;
        }
    }
    Some(others)
}

/// Whether an address with [`Matching::Never`] covers a place. It covers the names under its host
/// too, because whoever has a host can make those.
fn rules_out(never: Option<&Place>, place: &Place) -> bool {
    // An address that can't be read might be the one that the person ruled out.
    never.is_none_or(|never| is_within(&place.host, &never.host))
}

/// Whether the person ruled out this address of a login, there or with another of its addresses.
pub fn is_ruled_out(address: &Address, addresses: &[Address]) -> bool {
    let place = Place::parse(&address.url);
    address.matching == Matching::Never
        || addresses.iter().any(|other| {
            other.matching == Matching::Never
                && place
                    .as_ref()
                    .is_none_or(|place| rules_out(Place::parse(&other.url).as_ref(), place))
        })
}

/// Whether a login for the address `first` may also be for `other` without asking the person. Not
/// if only `other` is without https, because anyone on the same network could read it there.
pub fn is_same_website(first: &str, other: &str) -> bool {
    first == other
        || Place::parse(first)
            .zip(Place::parse(other))
            .is_some_and(|(first, other)| first.same_site(&other) && (other.https || !first.https))
}

/// Moves all addresses of a login to https, for when its password is replaced on a page with https.
/// Otherwise the new password could still be filled in over http. Those that can't be read stay as
/// they are, because the URL parser would repair them, and they fit no page until then.
pub fn upgrade(addresses: &mut [Address]) {
    for address in addresses {
        if Place::parse(&address.url).is_some_and(|place| !place.https)
            && let Ok(mut url) = Url::parse(&address.url)
            && url.set_scheme("https").is_ok()
        {
            address.url = url.into();
        }
    }
}

fn are_related(one: &str, other: &str) -> bool {
    RELATED
        .iter()
        .any(|group| group.contains(&one) && group.contains(&other))
}

/// Whether a page may use passkeys of `rp_id`, by the rule of WebAuthn. The RP ID must already be
/// in lower case and punycode.
pub fn rp_id_allowed(page: &Page, rp_id: &str) -> bool {
    let page = &page.0;
    if page.host == "localhost" {
        return rp_id == "localhost";
    }
    page.https && !page.only_exact && is_within(&page.host, rp_id) && is_within(rp_id, &page.site)
}

/// Where a passkey can be used, if that's more than the host of the page that asks.
pub fn wider_than_host(page: &Page, rp_id: &str) -> Option<Shown> {
    let whole = Page::of_site(&format!("https://{rp_id}")).ok()?;
    (whole.0.host != page.0.host).then(|| display(&whole))
}

/// Whether `host` is `domain` or a subdomain of it.
fn is_within(host: &str, domain: &str) -> bool {
    host.strip_suffix(domain)
        .is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
}

/// Where a page is, the way it should be shown to a person.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shown {
    /// The host. In front of it is `http://` if the connection isn't safe, and behind it the port
    /// if it's an unusual one.
    pub text: String,
    pub warning: Option<Warning>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Warning {
    /// Part of the name has letters of more than one script, such as Latin and Cyrillic.
    MixedScripts,
    /// Part of the name can be mistaken for Latin letters, or has letters that are rare in names.
    Lookalikes,
    /// Nobody can say where this address leads.
    Unreadable,
}

pub fn display(page: &Page) -> Shown {
    let (host, warning) = readable_host(page);
    let scheme = if page.0.https { "" } else { "http://" };
    let text = if page.0.has_default_port() {
        format!("{scheme}{host}")
    } else {
        format!("{scheme}{host}:{}", page.0.port)
    };
    Shown { text, warning }
}

/// Where an address of a login leads, for asking about it. Without its other parts, which could
/// mislead.
pub fn display_address(address: &str) -> Shown {
    match Place::parse(address) {
        Some(place) => display(&Page(place)),
        None => Shown {
            text: Name::new(address).text().to_owned(),
            warning: is_unreadable(address).then_some(Warning::Unreadable),
        },
    }
}

/// The page's host with its real letters, or in punycode and with a warning if those could mislead.
pub fn readable_host(page: &Page) -> (String, Option<Warning>) {
    let host = &page.0.host;
    if !host.split('.').any(|label| label.starts_with("xn--")) {
        return (host.clone(), None);
    }
    let text = quirks::domain_to_unicode(host);
    // Top-level domains are handed out with care, and `.рус` looks like Latin letters.
    let name = text
        .rsplit_once('.')
        .map_or(text.as_str(), |(name, _)| name);
    let warning = if text.is_empty() {
        Some(Warning::Lookalikes)
    } else {
        text.split('.').find_map(script_warning).or_else(|| {
            name.split(['.', '-'])
                .any(looks_latin)
                .then_some(Warning::Lookalikes)
        })
    };
    let host = if warning.is_some() {
        host.clone()
    } else {
        text
    };
    (host, warning)
}

/// Any other text that is shown to the person, such as a user name. Websites and imported files
/// choose these, so there is no other way to make one than to clean it. It can still say anything:
/// a window has to show it as a name, apart from its own words.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Name(String);

impl Name {
    /// Puts everything on one line, and leaves out what can't be seen or changes the direction of
    /// the text around it.
    pub fn new(text: &str) -> Self {
        let visible: String = text
            .chars()
            .filter(|letter| !is_invisible(*letter))
            .map(|letter| if letter.is_control() { ' ' } else { letter })
            .collect();
        let line = visible.split_whitespace().collect::<Vec<_>>().join(" ");
        let count = line.chars().count();
        if count <= LONGEST_NAME {
            return Self(line);
        }
        // Many names are websites, and what is at the end of those decides whose they are.
        let half = LONGEST_NAME / 2;
        let start: String = line.chars().take(half).collect();
        let end: String = line.chars().skip(count - half).collect();
        Self(format!("{start}…{end}"))
    }

    pub fn text(&self) -> &str {
        &self.0
    }
}

/// What Unicode says should be ignored when it's shown, marks for the direction of text, and
/// letters that look like nothing.
fn is_invisible(letter: char) -> bool {
    matches!(letter,
        '\u{ad}' | '\u{34f}' | '\u{61c}' | '\u{115f}' | '\u{1160}' | '\u{17b4}' | '\u{17b5}'
        | '\u{180b}'..='\u{180f}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}'
        | '\u{2060}'..='\u{206f}' | '\u{2800}' | '\u{3164}' | '\u{fe00}'..='\u{fe0f}'
        | '\u{feff}' | '\u{ffa0}' | '\u{fff0}'..='\u{fffb}' | '\u{1bca0}'..='\u{1bca3}'
        | '\u{1d173}'..='\u{1d17a}' | '\u{e0000}'..='\u{e0fff}')
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Script {
    Latin,
    Greek,
    Cyrillic,
    Hebrew,
    Arabic,
    Devanagari,
    Thai,
    Korean,
    /// Japanese mixes its own letters with Chinese ones.
    ChineseOrJapanese,
}

/// The common scripts. Letters that aren't here get a warning, which is the safe side.
fn script(letter: char) -> Option<Script> {
    Some(match letter {
        // Latin letters that are easily taken for i, k, n and p.
        'ı' | 'ĸ' | 'ŋ' | 'þ' => return None,
        'a'..='z' | 'ß'..='ö' | 'ø'..='ž' => Script::Latin,
        'Ͱ'..='Ͽ' => Script::Greek,
        'Ѐ'..='ԯ' => Script::Cyrillic,
        '\u{5d0}'..='\u{5ea}' => Script::Hebrew,
        '\u{620}'..='\u{6ff}' => Script::Arabic,
        '\u{900}'..='\u{97f}' => Script::Devanagari,
        '\u{e01}'..='\u{e59}' => Script::Thai,
        '가'..='힣' => Script::Korean,
        '々' | 'ぁ'..='ゖ' | 'ァ'..='ヺ' | 'ー' | '㐀'..='䶿' | '一'..='鿿' => {
            Script::ChineseOrJapanese
        }
        _ => return None,
    })
}

fn is_neutral(letter: char) -> bool {
    matches!(letter, '0'..='9' | '-' | '_')
}

fn script_warning(label: &str) -> Option<Warning> {
    let mut first = None;
    for letter in label.chars().filter(|letter| !is_neutral(*letter)) {
        let Some(script) = script(letter) else {
            return Some(Warning::Lookalikes);
        };
        if *first.get_or_insert(script) != script {
            return Some(Warning::MixedScripts);
        }
    }
    None
}

/// Whether a word has only Cyrillic or Greek letters that look like Latin ones.
fn looks_latin(word: &str) -> bool {
    let mut letters = word
        .chars()
        .filter(|letter| !is_neutral(*letter))
        .peekable();
    letters.peek().is_some()
        && letters.all(|letter| "асԁеԍһіјӏорԛѕԝхуүъьҽпгкѵѡαγηικνορτυχωϲϳ".contains(letter))
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::model::{Address, Algorithm};

    use Matching::{ExactHost, Never, WholeSite};

    fn page(origin: &str) -> Page {
        Page::of_site(origin).unwrap()
    }

    fn login(addresses: &[(&str, Matching)], approved: &[&str]) -> About {
        About::Login {
            name: String::new(),
            username: String::new(),
            addresses: addresses
                .iter()
                .map(|(url, matching)| Address {
                    url: (*url).to_owned(),
                    matching: *matching,
                })
                .collect(),
            approved_sites: approved.iter().map(|&site| site.to_owned()).collect(),
        }
    }

    fn fit(saved: &str, matching: Matching, origin: &str) -> Fit {
        fits(&page(origin), &login(&[(saved, matching)], &[]))
    }

    fn whole(saved: &str, origin: &str) -> bool {
        fit(saved, WholeSite, origin) == Fit::Yes
    }

    fn exact(saved: &str, origin: &str) -> bool {
        fit(saved, ExactHost, origin) == Fit::Yes
    }

    #[test]
    fn a_login_fits_its_whole_site() {
        for origin in [
            "https://example.com",
            "https://login.example.com",
            "https://a.b.example.com:8443",
            "https://EXAMPLE.com/",
            "https://example.com:443",
        ] {
            assert!(whole("https://www.example.com/login?next=1#top", origin));
        }
    }

    #[test]
    fn phishing_addresses_dont_fit() {
        for origin in [
            "https://example.com.evil.net",
            "https://evil-example.com",
            "https://example-com.net",
            "https://example.co",
            "https://example.net",
            "https://examp1e.com",
            "https://com",
            // A Cyrillic letter, as such and in punycode.
            "https://ex\u{430}mple.com",
            "https://xn--exmple-4nf.com",
        ] {
            for matching in [WholeSite, ExactHost] {
                assert_eq!(fit("https://example.com", matching, origin), Fit::No);
            }
        }
        for lookalike in ["https://y0utube.com", "https://youtube.com.evil.net"] {
            assert_eq!(fit("https://google.com", WholeSite, lookalike), Fit::No);
        }
    }

    #[test]
    fn hosts_are_compared_after_normalizing() {
        assert!(whole("https://b\u{fc}cher.de", "https://xn--bcher-kva.de"));
        assert!(exact("https://EX%41MPLE.com", "https://example.com"));
        assert!(exact("http://0x7f.1", "http://127.0.0.1"));
        assert!(exact("http://[0:0::1]", "http://[::1]"));
    }

    #[test]
    fn strange_addresses_are_refused_everywhere() {
        let long_label = format!("https://{}.com", "a".repeat(64));
        let long_name = format!("https://{}com", "abc.".repeat(63));
        for address in [
            "",
            "null",
            "example.com",
            "example.com:443",
            "https://",
            "ftp://example.com",
            "file:///etc/passwd",
            "data:text/plain,hi",
            "blob:https://example.com/1",
            "https://example.com@evil.net",
            "https://user:password@example.com",
            "https://:password@example.com",
            "https://example.com.",
            "https://example.com..",
            "https://.example.com",
            "https://a..example.com",
            "https://exam\nple.com",
            "https://example.com\0",
            "https://example.com%00.evil.net",
            "https://exa mple.com",
            "https://*.example.com",
            "https://example.com:99999",
            "https://1.2.3.4.5",
            "https://[::1",
            long_label.as_str(),
            long_name.as_str(),
        ] {
            assert!(Page::of_site(address).is_err(), "{address:?}");
            assert!(Place::parse(address).is_none(), "{address:?}");
        }
    }

    #[test]
    fn a_page_is_only_an_origin() {
        for address in [
            "https://example.com/login",
            "https://example.com?a",
            "https://example.com#a",
            "https://example.com\\@evil.net",
        ] {
            assert!(Page::of_site(address).is_err());
        }
    }

    #[test]
    fn a_login_is_for_pages_of_one_website() {
        let all: Vec<_> = ["nas.local", "192.168.1.5", "www.example.com", "example.com"]
            .iter()
            .flat_map(|host| [80, 443, 5000, 8080].map(|port| format!("{host}:{port}")))
            .flat_map(|place| [format!("http://{place}"), format!("https://{place}")])
            .collect();
        for saved in &all {
            for origin in &all {
                let is_one = website(&page(saved)) == website(&page(origin));
                assert!(is_one || !whole(saved, origin), "{saved} on {origin}");
            }
        }
        assert_eq!(
            website(&page("https://www.example.com:5000")),
            "example.com"
        );
        assert_eq!(website(&page("https://nas.local:80")), "nas.local");
        assert_eq!(website(&page("http://[fe80::1]:5000")), "[fe80::1]:5000");
    }

    #[test]
    fn people_who_share_a_suffix_are_different_sites() {
        assert_eq!(site(&page("https://www.example.co.uk")), "example.co.uk");
        assert_eq!(site(&page("https://x.alice.github.io")), "alice.github.io");
        for (saved, origin) in [
            ("https://alice.github.io", "https://bob.github.io"),
            ("https://github.io", "https://bob.github.io"),
            ("https://alice.github.io", "https://github.io"),
            ("https://alice.co.uk", "https://bob.co.uk"),
            ("https://co.uk", "https://bob.co.uk"),
            // Public suffixes with other letters.
            (
                "https://alice.\u{516c}\u{53f8}.cn",
                "https://bob.\u{516c}\u{53f8}.cn",
            ),
        ] {
            assert!(!whole(saved, origin));
        }
        assert!(whole("https://github.io", "https://github.io"));
    }

    #[test]
    fn https_logins_are_never_offered_on_http() {
        for matching in [WholeSite, ExactHost] {
            let fit = |saved, origin| fit(saved, matching, origin);
            assert_eq!(fit("https://example.com", "http://example.com"), Fit::No);
            assert_eq!(fit("http://example.com", "https://example.com"), Fit::Yes);
            assert_eq!(fit("http://example.com", "http://example.com"), Fit::Yes);
        }
        assert_eq!(
            fit("https://example.com:80", ExactHost, "http://example.com"),
            Fit::No
        );
        assert_eq!(
            fit("http://google.com", WholeSite, "http://youtube.com"),
            Fit::No
        );
    }

    #[test]
    fn ports_matter_for_exact_hosts() {
        assert!(whole("https://example.com:8443", "https://example.com"));
        assert!(exact(
            "https://example.com:8443",
            "https://example.com:8443"
        ));
        assert!(!exact("https://example.com:8443", "https://example.com"));
        assert!(!exact("http://example.com:8080", "https://example.com"));
        assert!(!exact("https://example.com", "https://www.example.com"));
    }

    #[test]
    fn hosts_without_a_domain_match_only_exactly() {
        for host in ["192.168.1.1", "[fe80::1]", "localhost", "router"] {
            let saved = format!("http://{host}:8080");
            assert!(whole(&saved, &saved));
            assert!(!whole(&saved, &format!("http://{host}")));
            assert!(!whole(&saved, &format!("http://{host}:8081")));
            assert_eq!(site(&page(&saved)), host);
        }
        for host in [
            "nas.local",
            "nas.lan",
            "nas.internal",
            "nas.home.arpa",
            "app.localhost",
            "a.nas.local",
            "a.nas.home.arpa",
            "nas.unlisted",
        ] {
            let saved = format!("http://{host}:5000");
            assert!(whole(&saved, &saved));
            for other in [
                format!("http://{host}:8080"),
                format!("http://{host}"),
                format!("http://other.{host}:5000"),
            ] {
                assert!(!whole(&saved, &other), "{other}");
                assert!(!whole(&other, &saved), "{other}");
            }
            assert_eq!(site(&page(&saved)), host);
            assert_eq!(website(&page(&saved)), format!("{host}:5000"));
            assert!(whole(&format!("http://{host}"), &format!("https://{host}")));
        }
        assert!(whole("http://192.168.1.1", "https://192.168.1.1"));
        assert!(!whole("http://192.168.1.1", "http://192.168.1.2"));
        assert!(!whole("http://192.168.1.1", "http://10.168.1.1"));
        assert!(!whole("http://localhost", "http://a.localhost"));
        assert!(!whole("http://a.localhost", "http://localhost"));
    }

    #[test]
    fn frames_from_other_sites_get_nothing() {
        let parse = |frame: &str, tab: &str| Page::parse(&[tab.to_owned(), frame.to_owned()]);
        assert!(parse("https://login.example.com", "https://www.example.com").is_ok());
        for (frame, tab) in [
            ("https://example.com", "https://evil.net"),
            ("https://alice.github.io", "https://bob.github.io"),
            ("https://example.com", "http://example.com"),
            ("http://example.com", "https://example.com"),
            ("https://youtube.com", "https://google.com"),
            ("http://localhost:1", "http://localhost:2"),
            ("https://example.com", "null"),
            ("null", "https://example.com"),
        ] {
            assert!(parse(frame, tab).is_err());
        }
        // The login is for the frame, not for the tab around it.
        let frame = parse("https://a.example.com", "https://example.com").unwrap();
        let about = login(&[("https://example.com", ExactHost)], &[]);
        assert_eq!(fits(&frame, &about), Fit::No);
    }

    #[test]
    fn every_frame_around_the_page_counts() {
        let parse = |origins: &[&str]| {
            let origins: Vec<_> = origins.iter().map(|&origin| origin.to_owned()).collect();
            Page::parse(&origins)
        };
        let (tab, own) = ("https://example.com", "https://login.example.com");
        assert_eq!(
            parse(&[tab, "https://a.example.com", own]).unwrap(),
            page(own)
        );
        for between in ["https://evil.net", "http://example.com", "null", ""] {
            assert!(parse(&[tab, between, own]).is_err(), "{between}");
            assert!(parse(&[tab, own, between, own]).is_err(), "{between}");
        }
        assert!(parse(&[]).is_err());
    }

    #[test]
    fn all_addresses_move_to_https() {
        let addresses = [
            ("http://example.com/login", WholeSite),
            ("HTTP://www.example.com:8080", ExactHost),
            ("http://192.168.1.1", Never),
            ("https://example.com:81/", WholeSite),
            ("nonsense", WholeSite),
        ];
        let About::Login { mut addresses, .. } = login(&addresses, &[]) else {
            panic!("not a login");
        };
        upgrade(&mut addresses);
        assert!(addresses.into_iter().map(|address| address.url).eq([
            "https://example.com/login",
            "https://www.example.com:8080/",
            "https://192.168.1.1/",
            "https://example.com:81/",
            "nonsense",
        ]));
    }

    #[test]
    fn never_wins_over_other_addresses() {
        let site = ("https://example.com", WholeSite);
        let about = login(&[site, ("http://forum.example.com:81/x", Never)], &[]);
        assert_eq!(fits(&page("https://forum.example.com"), &about), Fit::No);
        assert_eq!(fits(&page("https://example.com"), &about), Fit::Yes);

        let about = login(
            &[
                ("https://google.com", WholeSite),
                ("https://www.youtube.com", Never),
            ],
            &["youtube.com"],
        );
        assert_eq!(fits(&page("https://www.youtube.com"), &about), Fit::No);
        assert_eq!(fits(&page("https://youtube.com"), &about), Fit::Approved);

        let about = login(&[site, ("https://forum.example.com", Never)], &[]);
        for (origin, fit) in [
            ("https://x.forum.example.com", Fit::No),
            ("https://a.b.forum.example.com:8443", Fit::No),
            ("https://myforum.example.com", Fit::Yes),
        ] {
            assert_eq!(fits(&page(origin), &about), fit, "{origin}");
        }

        let unreadable = login(&[site, ("forum.example.com", Never)], &[]);
        assert_eq!(fits(&page("https://example.com"), &unreadable), Fit::No);
    }

    #[test]
    fn only_the_same_website_needs_no_question() {
        for (first, other, same) in [
            ("https://example.com/a", "https://www.example.com:81/", true),
            ("http://example.com", "https://example.com", true),
            ("https://example.com", "http://example.com", false),
            ("https://example.com", "https://example.org", false),
            ("https://google.com", "https://youtube.com", false),
            ("https://alice.github.io", "https://bob.github.io", false),
            ("http://nas.local:1", "http://nas.local:2", false),
            ("https://example.com", "nonsense", false),
            ("nonsense", "nonsense", true),
            ("nonsense", "https://example.com", false),
        ] {
            assert_eq!(is_same_website(first, other), same, "{first} {other}");
        }
    }

    #[test]
    fn addresses_are_shown_without_their_other_parts() {
        let shown = |address| display_address(address).text;
        assert_eq!(shown("https://example.net/example.com?a"), "example.net");
        assert_eq!(shown("http://nas.local:81/x"), "http://nas.local:81");
        assert_eq!(shown("androidapp://a.b\n\u{202e}"), "androidapp://a.b");
        for (address, warning) in [
            ("https://example.net", None),
            ("androidapp://a.b", None),
            ("http://a.b\t", Some(Warning::Unreadable)),
        ] {
            assert_eq!(display_address(address).warning, warning);
        }
    }

    #[test]
    fn addresses_that_cannot_be_read_are_never_repaired() {
        let long = format!("http://example.org{}", "/a/..".repeat(LONGEST_ADDRESS / 5));
        for bad in [
            "http://exam\tple.org",
            "http://example.org\n",
            "\u{1}http://example.org",
            "ht\ntp://example.org",
            "HTTP:example.org\r",
            "http://example.org/\u{7f}",
            "http://example.com@example.org",
            &long,
        ] {
            assert!(is_unreadable(bad), "{bad:?}");
            let About::Login { mut addresses, .. } =
                login(&[("http://example.com", WholeSite), (bad, WholeSite)], &[])
            else {
                panic!("not a login");
            };
            let page = page("https://example.com");
            assert_eq!(other_sites(&page, &addresses, &[]), None, "{bad:?}");
            upgrade(&mut addresses);
            assert_eq!(addresses[0].url, "https://example.com/");
            assert_eq!(addresses[1].url, bad);
            // One that is ruled out gets no password, so nobody has to hear about it.
            addresses[1].matching = Never;
            assert_eq!(other_sites(&page, &addresses, &[]), Some(vec![]));
        }
        for other in ["", "nonsense", "androidapp://a.b\t", "https://example.org"] {
            assert!(!is_unreadable(other), "{other}");
        }
    }

    #[test]
    fn long_addresses_are_never_read() {
        let long = format!("https://example.com/{}", "a".repeat(LONGEST_ADDRESS - 20));
        assert!(whole(&long, "https://example.com"));
        assert!(!whole(&(long + "a"), "https://example.com"));
        let name = format!("https://{}.example.com", "東".repeat(300_000));
        let about = login(&[(name.as_str(), WholeSite); 30], &[]);
        let start = std::time::Instant::now();
        assert_eq!(fits(&page("https://example.com"), &about), Fit::No);
        assert!(start.elapsed().as_millis() < 500);
    }

    #[test]
    fn related_sites_need_approval() {
        let youtube = page("https://www.youtube.com");
        let google = ("https://accounts.google.com", WholeSite);
        assert_eq!(
            fits(&youtube, &login(&[google], &[])),
            Fit::AskFirst("youtube.com".to_owned())
        );
        assert_eq!(
            fits(&youtube, &login(&[google], &["youtube.com"])),
            Fit::Approved
        );
        assert_eq!(
            fits(&youtube, &login(&[google], &["amazon.com"])),
            Fit::AskFirst("youtube.com".to_owned())
        );
        let exact = login(&[("https://google.com", ExactHost)], &["youtube.com"]);
        assert_eq!(fits(&youtube, &exact), Fit::No);
        // Approval alone isn't enough.
        let approved = login(&[google], &["evil.net"]);
        assert_eq!(fits(&page("https://evil.net"), &approved), Fit::No);
    }

    #[test]
    fn the_table_of_related_sites_has_only_registrable_domains() {
        for group in RELATED {
            for name in *group {
                let page = page(&format!("https://{name}"));
                assert_eq!(site(&page), *name);
                assert!(!page.0.only_exact);
            }
        }
    }

    #[test]
    fn passkeys_arent_offered_as_logins() {
        let about = About::Passkey {
            rp_id: "example.com".to_owned(),
            user_name: String::new(),
            credential_id: Vec::new(),
            algorithm: Algorithm::MlDsa65,
        };
        assert_eq!(fits(&page("https://example.com"), &about), Fit::No);
    }

    #[test]
    fn rp_ids_follow_webauthn() {
        for (origin, rp_id, allowed) in [
            ("https://example.com", "example.com", true),
            ("https://a.b.example.com:8443", "example.com", true),
            ("https://a.b.example.com", "b.example.com", true),
            ("https://a.b.example.com", "a.b.example.com", true),
            ("https://example.com", "a.example.com", false),
            ("https://a.example.com", "b.example.com", false),
            ("https://a.example.com", "com", false),
            ("https://evilexample.com", "example.com", false),
            ("https://example.com.evil.net", "example.com", false),
            ("https://example.com", "", false),
            ("https://example.com", ".com", false),
            ("https://a.example.com", ".example.com", false),
            ("https://example.com", "example.com.", false),
            ("https://example.com", "Example.com", false),
            ("https://example.com", "https://example.com", false),
            ("http://example.com", "example.com", false),
            ("https://alice.github.io", "github.io", false),
            ("https://alice.github.io", "alice.github.io", true),
            ("https://github.io", "github.io", false),
            ("https://a.example.co.uk", "co.uk", false),
            ("https://127.0.0.1", "127.0.0.1", false),
            ("https://127.0.0.1", "0.0.1", false),
            ("https://[::1]", "[::1]", false),
            ("https://intranet", "intranet", false),
            // Another program may answer on another port, or under another name.
            ("https://nas.local", "nas.local", false),
            ("https://a.nas.local", "nas.local", false),
            ("https://a.nas.home.arpa", "nas.home.arpa", false),
            ("http://localhost:8080", "localhost", true),
            ("https://localhost", "localhost", true),
            ("http://localhost", "example.com", false),
            ("http://a.localhost", "localhost", false),
            ("https://google.com", "youtube.com", false),
        ] {
            assert_eq!(
                rp_id_allowed(&page(origin), rp_id),
                allowed,
                "{origin} {rp_id}"
            );
        }
    }

    #[test]
    fn harmless_names_are_shown_with_their_letters() {
        for (host, text) in [
            ("example.com", "example.com"),
            ("[::1]", "[::1]"),
            ("xn--bcher-kva.de", "b\u{fc}cher.de"),
            ("москва.рф", "москва.рф"),
            ("москва.рус", "москва.рус"),
            ("ελλάδα.gr", "ελλάδα.gr"),
            ("東京タワー.jp", "東京タワー.jp"),
            ("한국.kr", "한국.kr"),
        ] {
            let shown = display(&page(&format!("https://{host}")));
            assert_eq!(shown.text, text);
            assert_eq!(shown.warning, None);
        }
    }

    #[test]
    fn misleading_names_are_shown_in_punycode() {
        for (host, warning) in [
            ("ex\u{430}mple.com", Warning::MixedScripts),
            ("comノsign-in.net", Warning::MixedScripts),
            // Entirely Cyrillic, entirely Greek, and one word of several.
            ("аррӏе.com", Warning::Lookalikes),
            ("νονο.com", Warning::Lookalikes),
            ("аррӏе-москва.com", Warning::Lookalikes),
            ("аррӏе.example.com", Warning::Lookalikes),
            // Latin letters with a dot below, without a dot, and from the phonetic alphabet.
            ("\u{1ea1}pple.com", Warning::Lookalikes),
            ("paypaı.com", Warning::Lookalikes),
            ("\u{251}pple.com", Warning::Lookalikes),
        ] {
            let page = page(&format!("https://{host}"));
            let shown = display(&page);
            assert_eq!(shown.warning, Some(warning), "{host}");
            assert_eq!(shown.text, page.0.host);
            assert!(shown.text.is_ascii() && shown.text.contains("xn--"));
        }
    }

    #[test]
    fn unusual_connections_are_visible() {
        for (origin, text) in [
            ("https://example.com:443", "example.com"),
            ("http://example.com", "http://example.com"),
            ("http://example.com:8080", "http://example.com:8080"),
            ("https://example.com:80", "example.com:80"),
            ("http://xn--bcher-kva.de", "http://b\u{fc}cher.de"),
        ] {
            assert_eq!(display(&page(origin)).text, text);
        }
    }

    #[test]
    fn origins_are_written_in_one_way() {
        for (origin, written) in [
            ("HTTPS://EXAMPLE.com:443/", "https://example.com"),
            ("http://example.com:80", "http://example.com"),
            ("http://example.com:443", "http://example.com:443"),
            ("https://b\u{fc}cher.de:81", "https://xn--bcher-kva.de:81"),
        ] {
            assert_eq!(page(origin).origin(), written);
        }
    }

    #[test]
    fn names_are_one_short_visible_line() {
        for (text, clean) in [
            ("someone@example.com", "someone@example.com"),
            (
                "Zo\u{eb} \u{5e9}\u{5dc}\u{5d5}\u{5dd} 東京",
                "Zo\u{eb} \u{5e9}\u{5dc}\u{5d5}\u{5dd} 東京",
            ),
            ("one\r\ntwo\u{2028}three\u{85}\0four", "one two three four"),
            ("  far \u{3000}\t away ", "far away"),
            (
                "\u{202e}moc.live\u{202c}\u{2066}\u{200f}\u{61c}",
                "moc.live",
            ),
            ("a\u{200b}\u{feff}\u{ad}\u{3164}\u{e0041}b", "ab"),
            ("\u{202e}", ""),
        ] {
            assert_eq!(Name::new(text).text(), clean);
        }
        let long = Name::new(&"€\n".repeat(900_000));
        assert_eq!(long.text().chars().count(), LONGEST_NAME + 1);
        assert!(long.text().contains('…'));
        let long = Name::new(&format!("{}evil.test", "accounts.bank.test.".repeat(4)));
        assert!(long.text().ends_with("bank.test.evil.test"));
        assert_eq!(Name::new(&"a".repeat(64)).text(), "a".repeat(64));
    }

    const HOSTS: [&str; 12] = [
        "example.com",
        "google.com",
        "youtube.com",
        "amazon.de",
        "amazon.com",
        "alice.github.io",
        "bob.github.io",
        "github.io",
        "co.uk",
        "localhost",
        "nas.local",
        "127.0.0.1",
    ];

    /// What only a more forgiving parser takes out, and where to put it.
    fn odd_letters() -> impl Strategy<Value = (String, prop::sample::Index)> {
        (
            "|[\t\n\r\u{0}\u{1f}\u{7f}\u{85} ]{1,2}",
            any::<prop::sample::Index>(),
        )
    }

    /// Addresses that are close enough to each other to match often.
    fn address() -> impl Strategy<Value = String> {
        (
            prop::sample::select(vec!["https", "http"]),
            prop::sample::select(vec!["", "a.", "example.com.", "www.", "\u{430}."]),
            prop::sample::select(HOSTS.to_vec()),
            prop::sample::select(vec!["", ":443", ":8080"]),
        )
            .prop_map(|(scheme, sub, name, port)| format!("{scheme}://{sub}{name}{port}"))
    }

    fn saved_address() -> impl Strategy<Value = (String, Matching)> {
        (
            address(),
            prop::sample::select(vec![WholeSite, WholeSite, ExactHost, Never]),
        )
    }

    fn check_yes(page: &Page, addresses: &[(String, Matching)], approved: &[String]) {
        let borrowed: Vec<_> = addresses
            .iter()
            .map(|(url, matching)| (url.as_str(), *matching))
            .collect();
        let approved: Vec<_> = approved.iter().map(String::as_str).collect();
        let fit = fits(page, &login(&borrowed, &approved));
        if !matches!(fit, Fit::Yes | Fit::Approved) {
            return;
        }
        let page = &page.0;
        let same = addresses.iter().any(|(url, matching)| {
            Place::parse(url).is_some_and(|saved| {
                *matching != Never && saved.site == page.site && (page.https || !saved.https)
            })
        });
        assert!(if fit == Fit::Yes {
            same
        } else {
            page.https && approved.contains(&page.site.as_str())
        });
        assert!(!addresses.iter().any(|(url, matching)| {
            *matching == Never
                && Place::parse(url).is_none_or(|saved| is_within(&page.host, &saved.host))
        }));
    }

    proptest! {
        #[test]
        fn yes_means_the_same_site_or_an_approved_one(
            origin in address(),
            addresses in prop::collection::vec(saved_address(), 0..4),
            approved in prop::collection::vec(
                prop::sample::select(vec!["youtube.com", "amazon.de", "evil.net"]), 0..3),
        ) {
            if let Ok(page) = Page::of_site(&origin) {
                let approved: Vec<_> = approved.into_iter().map(str::to_owned).collect();
                check_yes(&page, &addresses, &approved);
            }
        }

        #[test]
        fn a_new_password_goes_only_where_the_question_says(
            origin in address(),
            saved in prop::collection::vec((saved_address(), odd_letters(), any::<bool>()), 1..4),
        ) {
            let mut addresses: Vec<_> = (saved.into_iter())
                .map(|((mut url, matching), (letters, place), is_long)| {
                    let places: Vec<_> = url.char_indices().map(|(at, _)| at).collect();
                    url.insert_str(*place.get(&places), &letters);
                    if is_long {
                        url.push_str(&"/a/..".repeat(LONGEST_ADDRESS / 5));
                    }
                    Address { url, matching }
                })
                .collect();
            if let Ok(page) = Page::of_site(&origin) && page.0.https {
                let about = |addresses: &[Address]| About::Login {
                    name: String::new(),
                    username: String::new(),
                    addresses: addresses.to_vec(),
                    approved_sites: Vec::new(),
                };
                let before = about(&addresses);
                let others = other_sites(&page, &addresses, &[]);
                upgrade(&mut addresses);
                let after = about(&addresses);
                for name in HOSTS {
                    for scheme in ["https", "http"] {
                        let there = Page::of_site(&format!("{scheme}://{name}")).unwrap();
                        let fits_now = fits(&there, &after) != Fit::No;
                        prop_assert!(!fits_now || fits(&there, &before) != Fit::No);
                        // Related websites have a question of their own.
                        if let Some(others) = &others && fits(&there, &after) == Fit::Yes {
                            let is_named = others.iter().any(|other| {
                                let other = format!("https://{}", other.text);
                                there.0.same_site(&Page::of_site(&other).unwrap().0)
                            });
                            prop_assert!(is_named || there.0.same_site(&page.0));
                        }
                    }
                }
            }
        }

        #[test]
        fn nothing_panics(
            origin in "(https?://)?\\PC{0,40}",
            other in any::<String>(),
            url in "https?://[a-zA-Zа-я0-9.:@%\\[\\]/-]{0,40}",
        ) {
            for text in [&origin, &other, &url] {
                if let Ok(page) = Page::of_site(text) {
                    let shown = display(&page).text;
                    // What is shown must lead to the same place.
                    let address = if shown.starts_with("http://") {
                        shown
                    } else {
                        format!("https://{shown}")
                    };
                    prop_assert_eq!(&Page::of_site(&address).unwrap(), &page);
                    prop_assert_eq!(&Page::of_site(&page.origin()).unwrap(), &page);
                    prop_assert!(is_within(&page.0.host, site(&page)));
                    rp_id_allowed(&page, &other);
                    check_yes(
                        &page,
                        &[(other.clone(), WholeSite), (url.clone(), ExactHost)],
                        std::slice::from_ref(&other),
                    );
                }
                let _ = Page::parse(&["https://example.com".to_owned(), text.clone()]);
                prop_assert!(Name::new(text).text().chars().count() <= LONGEST_NAME + 1);
            }
        }
    }
}
