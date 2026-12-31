//! Checks how our changed copy of `servo-net` gets the cookies of the last time back and gives out
//! what has to be saved. A made-up place for them stands in for the vault. All websites are on one
//! local server, which notes the cookies that it gets.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::Command;
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime};

use embedder_traits::{EventLoopWaker, GenericEmbedderProxy};
use headers::{Expires, HeaderMapExt, SecWebsocketAccept, SecWebsocketKey};
use http::{HeaderMap, HeaderValue};
use net::cookie::ServoCookie;
use net::protocols::ProtocolRegistry;
use net::resource_thread::new_resource_threads;
use net::sign_ins::{Load, SignIns, changes, forget, keep_in, not_saved};
use net_traits::blob_url_store::UrlWithBlobClaim;
use net_traits::pub_domains::Site;
use net_traits::request::{
    CredentialsMode, Destination, InsecureRequestsPolicy, Origin, RedirectMode, Referrer,
    RequestBuilder, RequestClient, RequestId, RequestMode,
};
use net_traits::{
    AsyncRuntime, CookieSource, CoreResourceMsg, CoreResourceThread, FetchChannels,
    FetchResponseMsg, WebSocketDomAction, WebSocketNetworkEvent, fetch_async,
};
use profile_traits::generic_callback::GenericCallback;
use serde::{Deserialize, Serialize};
// Brings the list of domains that are shared by several people, such as `github.io`.
use servo as _;
use servo_base::generic_channel::{self, LazyCallback, lazy_callback};
use servo_config::opts::{Opts, initialize_options};
use servo_url::ServoUrl;

/// Long enough for a slow and busy computer.
const LONG: Duration = Duration::from_secs(60);

/// Lets the requests get to where they wait. If they don't in time, the test may miss a mistake, but
/// it never fails because of that.
const MOMENT: Duration = Duration::from_millis(500);

/// How many domains there are for `any_bytes_are_safe`.
const BROKEN: usize = 60;

/// More than there are threads for work that waits.
const MANY: usize = 600;

type Answer = Box<dyn FnMut() -> Load + Send>;

/// Where the cookies are kept in these tests. Each test has domains of its own.
#[derive(Default)]
struct Place {
    answers: Mutex<HashMap<String, Arc<Mutex<Answer>>>>,
    /// The domain of each call of `load`, and whether it may ask.
    calls: Mutex<Vec<(String, bool)>>,
}

impl SignIns for Place {
    fn load(&self, domain: &str, may_ask: bool) -> Load {
        self.calls.lock().unwrap().push((domain.into(), may_ask));
        let answer = self.answers.lock().unwrap().get(domain).cloned();
        answer.map_or(Load::Nothing, |answer| {
            let mut answer = answer.lock().unwrap_or_else(|error| error.into_inner());
            answer()
        })
    }
}

static PLACE: LazyLock<Arc<Place>> = LazyLock::new(Default::default);

/// Decides what `load` says about a domain from now on.
fn when_asked(domain: &str, answer: impl FnMut() -> Load + Send + 'static) {
    let answer: Answer = Box::new(answer);
    let mut answers = PLACE.answers.lock().unwrap();
    answers.insert(domain.into(), Arc::new(Mutex::new(answer)));
}

/// Whether each call of `load` for the domain was allowed to ask.
fn may_ask(domain: &str) -> Vec<bool> {
    let calls = PLACE.calls.lock().unwrap();
    let own = calls.iter().filter(|(called, _)| called == domain);
    own.map(|(_, may_ask)| *may_ask).collect()
}

/// How often `load` was called for the domain.
fn calls(domain: &str) -> usize {
    may_ask(domain).len()
}

type Changes = Vec<Option<Vec<u8>>>;

/// What has to be saved for this domain since the last time. All tests share the list, so each one
/// leaves what belongs to the others.
fn changes_of(domain: &str) -> Changes {
    static ALL: Mutex<Vec<(String, Option<Vec<u8>>)>> = Mutex::new(vec![]);
    let mut all = ALL.lock().unwrap();
    let new = changes().into_iter();
    all.extend(new.map(|change| (change.domain, change.cookies.map(|bytes| bytes.to_vec()))));
    let own = all.extract_if(.., |(changed, _)| changed == domain);
    own.map(|(_, cookies)| cookies).collect()
}

/// What is left at the end of all changes, or `None` if nothing changed.
fn last_change(domain: &str) -> Option<Option<Vec<u8>>> {
    changes_of(domain).pop()
}

#[derive(Clone)]
struct NoWaker;

impl EventLoopWaker for NoWaker {
    fn clone_box(&self) -> Box<dyn EventLoopWaker> {
        Box::new(self.clone())
    }

    fn wake(&self) {}
}

struct Network {
    public: Mutex<CoreResourceThread>,
    private: Mutex<CoreResourceThread>,
    runtime: Mutex<Box<dyn AsyncRuntime>>,
}

/// The network code can only start once in each process.
static NETWORK: LazyLock<Network> = LazyLock::new(|| {
    keep_in(PLACE.clone());
    let process = if ends_the_network() { "last" } else { "all" };
    let hosts = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("hosts-{process}"));
    std::fs::write(&hosts, hosts_file()).unwrap();
    initialize_options(Opts {
        host_file: Some(hosts),
        ..Default::default()
    });
    let (public, private, runtime) = new_resource_threads(
        None,
        profile_traits::time::ProfilerChan(None),
        profile_traits::mem::ProfilerChan(generic_channel::channel().unwrap().0),
        GenericEmbedderProxy {
            sender: crossbeam_channel::unbounded().0,
            event_loop_waker: Box::new(NoWaker),
        },
        None,
        None,
        true,
        Arc::new(ProtocolRegistry::with_internal_protocols()),
    );
    Network {
        public: Mutex::new(public.core_thread),
        private: Mutex::new(private.core_thread),
        runtime: Mutex::new(runtime),
    }
});

/// Each domain also has a twin, see `saved`.
fn hosts_file() -> String {
    let mut names: Vec<String> = [
        "flags",
        "page",
        "frame",
        "image",
        "lie",
        "socket",
        "redirect",
        "beacon",
        "stranger",
        "worth",
        "out",
        "deleted",
        "same",
        "failed",
        "waits",
        "expiry",
        "private",
        "once",
        "other",
        "gone",
        "panic",
        "last",
        "crowd",
        "from",
        "late0",
        "late1",
        "late2",
        "rules",
        "planted",
        "chosen",
        "led",
        "slow",
        "main",
        "forgotten",
        "unvisited",
    ]
    .map(str::to_owned)
    .to_vec();
    names.extend((0..BROKEN).map(|number| format!("broken{number}")));
    names.extend((0..MANY).map(|number| format!("many{number}")));
    let line = |name| {
        format!("127.0.0.1 {name}.example www.{name}.example {name}.invalid www.{name}.invalid\n")
    };
    let shared = "127.0.0.1 github.io person.github.io\n".to_owned();
    names.iter().map(line).chain([shared]).collect()
}

/// The host of each request, its path, and its cookies.
static RECEIVED: Mutex<Vec<(String, String, String)>> = Mutex::new(vec![]);

/// While a test holds this, answers for `/held` don't come.
static HELD: Mutex<()> = Mutex::new(());

/// Sets the cookies that come after the question mark of the address, with `&` between them.
/// `/to?` leads to another address instead. WebSockets open and end at once.
static PORT: LazyLock<u16> = LazyLock::new(|| {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = server.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for connection in server.incoming() {
            let mut connection = connection.unwrap();
            std::thread::spawn(move || {
                let mut lines = BufReader::new(connection.try_clone().unwrap()).lines();
                while let Some(Ok(first)) = lines.next() {
                    let rest = lines.by_ref().map_while(Result::ok);
                    let head: Vec<_> = rest.take_while(|line| !line.is_empty()).collect();
                    let header = |name: &str| {
                        let mut parts = head.iter().filter_map(|line| line.split_once(": "));
                        let found = parts.find(|(found, _)| found.eq_ignore_ascii_case(name));
                        found.map(|(_, value)| value.to_owned()).unwrap_or_default()
                    };
                    let address = first.split(' ').nth(1).unwrap();
                    let (path, query) = address.split_once('?').unwrap_or((address, ""));
                    let host = header("host");
                    let host = host.split(':').next().unwrap().to_owned();
                    let received = (host, path.to_owned(), header("cookie"));
                    RECEIVED.lock().unwrap().push(received);
                    if path == "/held" {
                        drop(HELD.lock());
                    }
                    let mut answer = match path {
                        _ if !header("sec-websocket-key").is_empty() => {
                            let key = header("sec-websocket-key").parse().unwrap();
                            open_socket(key)
                        }
                        "/to" => format!("HTTP/1.1 302 Found\r\nLocation: {query}\r\n"),
                        _ => "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n".into(),
                    };
                    let cookies = query.split('&').filter(|cookie| cookie.contains('='));
                    for cookie in cookies.filter(|_| path != "/to") {
                        answer += &format!("Set-Cookie: {}\r\n", cookie.replace("%20", " "));
                    }
                    answer += "Cache-Control: no-store\r\nContent-Length: 0\r\n\r\n";
                    if connection.write_all(answer.as_bytes()).is_err() {
                        return;
                    }
                }
            });
        }
    });
    port
});

fn open_socket(key: HeaderValue) -> String {
    let mut headers = HeaderMap::new();
    headers.insert("sec-websocket-key", key);
    let key: SecWebsocketKey = headers.typed_get().unwrap();
    headers.typed_insert(SecWebsocketAccept::from(key));
    let accept = headers["sec-websocket-accept"].to_str().unwrap();
    format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Accept: {accept}\r\n"
    )
}

fn url(host: &str, path: &str) -> ServoUrl {
    ServoUrl::parse(&format!("http://{host}:{}/{path}", *PORT)).unwrap()
}

/// What a page of `from.example` asks for.
fn request(host: &str, path: &str, mode: RequestMode, destination: Destination) -> RequestBuilder {
    let origin = url("from.example", "").origin();
    let client = RequestClient {
        preloaded_resources: Default::default(),
        policy_container: Default::default(),
        origin: Origin::Origin(origin.clone()),
        is_nested_browsing_context: false,
        insecure_requests_policy: InsecureRequestsPolicy::DoNotUpgrade,
        upgrade_insecure_navigations_set: Default::default(),
        has_trustworthy_ancestor_origin: false,
        network_partition_key: Some(Site::from_origin(&origin)),
    };
    let address = UrlWithBlobClaim::from_url_without_having_claimed_blob(url(host, path));
    let redirect = match mode {
        RequestMode::Navigate => RedirectMode::Manual,
        _ => RedirectMode::Follow,
    };
    RequestBuilder::new(None, address, Referrer::NoReferrer)
        .origin(origin)
        .client(client)
        .mode(mode)
        .redirect_mode(redirect)
        .destination(destination)
        .credentials_mode(CredentialsMode::Include)
}

/// The page in a tab itself, chosen by the person.
fn page(host: &str, path: &str) -> RequestBuilder {
    page_by_itself(host, path).user_activation(true)
}

/// The same if another page leads the tab there.
fn page_by_itself(host: &str, path: &str) -> RequestBuilder {
    request(host, path, RequestMode::Navigate, Destination::Document)
}

fn image(host: &str, path: &str) -> RequestBuilder {
    request(host, path, RequestMode::NoCors, Destination::Image)
}

/// The same request from a page of `host` in its own tab.
fn by(host: &str, mut request: RequestBuilder) -> RequestBuilder {
    let origin = url(host, "").origin();
    let client = request.client.as_mut().unwrap();
    client.origin = Origin::Origin(origin.clone());
    client.network_partition_key = Some(Site::from_origin(&origin));
    request.origin(origin)
}

/// The channel gets whether there was an answer.
fn start_in(network: &Mutex<CoreResourceThread>, request: RequestBuilder) -> Receiver<bool> {
    let (sender, results) = channel();
    let callback = move |message| {
        if let FetchResponseMsg::ProcessResponseEOF(_, result, _) = message {
            let _ = sender.send(result.is_ok());
        }
    };
    fetch_async(&network.lock().unwrap(), request, None, Box::new(callback));
    results
}

fn start(request: RequestBuilder) -> Receiver<bool> {
    start_in(&NETWORK.public, request)
}

/// The cookies that the server got with its only request to this path.
fn cookies_at(host: &str, path: &str) -> String {
    let received = RECEIVED.lock().unwrap();
    let mut own = received
        .iter()
        .filter(|(at, to, _)| at == host && *to == format!("/{path}"));
    let (.., cookies) = own.next().expect("the server got no request");
    assert!(own.next().is_none(), "the server got several requests");
    cookies.clone()
}

/// Opens a page at a path that no other request uses, and returns the cookies that came with it.
fn visit(host: &str, path: &str) -> String {
    assert!(start(page(host, path)).recv_timeout(LONG).unwrap());
    cookies_at(host, path.split('?').next().unwrap())
}

fn send(message: CoreResourceMsg) {
    NETWORK.public.lock().unwrap().send(message).unwrap();
}

/// What a script can read there. The network thread has handled all earlier messages by then.
fn script_reads(url: ServoUrl) -> Option<String> {
    let (sender, answer) = generic_channel::channel().unwrap();
    let source = CookieSource::NonHTTP;
    send(CoreResourceMsg::GetCookieStringForUrl(url, sender, source));
    answer.recv().unwrap()
}

fn script_sets(url: ServoUrl, cookie: &str) {
    let cookie = ServoCookie::from_cookie_string(cookie, &url, CookieSource::HTTP).unwrap();
    let mut cookie = hyper_serde::Serde(cookie.cookie);
    // Pages send what the script wrote, and there is no domain in it.
    cookie.unset_domain();
    let source = CookieSource::NonHTTP;
    send(CoreResourceMsg::SetCookieForUrl(url, cookie, source, None));
}

/// What `changes` gives out for these cookies of a domain that ends in `.example`. The domain
/// itself stays untouched: they are set at the one with `.invalid` instead, which is as long.
fn saved(domain: &str, cookies: &str) -> Vec<u8> {
    let twin = domain.replace(".example", ".invalid");
    visit(&twin, &format!("set?{cookies}"));
    let bytes = last_change(&twin).unwrap().unwrap();
    for_the_other(&bytes)
}

/// Puts the real domain where its twin is in the bytes.
fn for_the_other(bytes: &[u8]) -> Vec<u8> {
    let (from, to) = (b".invalid", b".example");
    let mut bytes = bytes.to_vec();
    for start in 0..bytes.len().saturating_sub(from.len() - 1) {
        let part = &mut bytes[start..start + from.len()];
        if part == from {
            part.copy_from_slice(to);
        }
    }
    bytes
}

const SIGNED_IN: &str = "id=known;HttpOnly;Max-Age=1000";

/// `load` finds a sign-in for this domain.
fn is_signed_in(domain: &str) {
    let bytes = saved(domain, SIGNED_IN);
    when_asked(domain, move || Load::Saved(bytes.clone().into()));
}

type Ask = fn(&str) -> RequestBuilder;

#[test]
fn only_a_page_brings_what_was_saved() {
    let frame = |host: &str| request(host, "", RequestMode::Navigate, Destination::IFrame);
    // Only the browser itself says that something navigates. The rest can come from the page.
    let lie = |host: &str| request(host, "", RequestMode::NoCors, Destination::Document);
    let beacon = |host: &str| {
        let beacon = request(host, "", RequestMode::NoCors, Destination::None);
        beacon
            .keep_alive(true)
            .pipeline_id(Some(servo_base::id::TEST_PIPELINE_ID))
    };
    let redirect = |host: &str| image("from.example", &format!("to?{}", url(host, "")));
    let others: [(&str, Ask); 5] = [
        ("frame.example", frame),
        ("image.example", |host| image(host, "")),
        ("lie.example", lie),
        ("beacon.example", beacon),
        ("redirect.example", redirect),
    ];
    for (domain, request) in others {
        is_signed_in(domain);
        script_sets(url(domain, ""), "here=1;Max-Age=1000");
        let request = by(domain, request(domain));
        assert!(start(request).recv_timeout(LONG).unwrap());
        assert_eq!(cookies_at(domain, ""), "here=1", "{domain}");
        assert_eq!(calls(domain), 0, "{domain}");
        // Nobody knows yet what is saved.
        assert_eq!(changes_of(domain), []);
        assert_eq!(visit(domain, "later"), "id=known");
    }

    let domain = "page.example";
    is_signed_in(domain);
    assert_eq!(visit(domain, ""), "id=known");
    // Later ones don't need to ask again.
    assert_eq!(visit(domain, "later"), "id=known");
    assert_eq!(calls(domain), 1);
    // Getting it back is no change.
    assert_eq!(changes_of(domain), []);
}

/// Starts a WebSocket. It ends without the first of these, and the second is what the page hears.
fn socket(
    host: &str,
    path: &str,
) -> (
    LazyCallback<WebSocketDomAction>,
    Receiver<WebSocketNetworkEvent>,
) {
    let mut request = by(host, image(host, path));
    let mut address = request.url.url();
    address.as_mut_url().set_scheme("ws").unwrap();
    request.url = UrlWithBlobClaim::from_url_without_having_claimed_blob(address.clone());
    request.mode = RequestMode::WebSocket {
        protocols: vec![],
        original_url: address,
    };
    let (page, action_receiver) = lazy_callback();
    let (sender, events) = channel();
    let event_sender = GenericCallback::new(move |event| {
        let _ = sender.send(event.unwrap());
    });
    let channels = FetchChannels::WebSocket {
        event_sender: event_sender.unwrap(),
        action_receiver,
    };
    send(CoreResourceMsg::Fetch(request, channels));
    (page, events)
}

#[test]
fn a_socket_takes_the_cookies_that_are_there() {
    let domain = "socket.example";
    is_signed_in(domain);
    script_sets(url(domain, ""), "here=1");
    let (_page, events) = socket(domain, "socket");
    events.recv_timeout(LONG).unwrap();
    assert_eq!(cookies_at(domain, "socket"), "here=1");
    assert_eq!(calls(domain), 0);
}

/// Waits until the server has the request that it won't answer yet.
fn wait_for_held(domain: &str) {
    let start = Instant::now();
    let has_come = |(host, path, _): &(String, String, String)| host == domain && path == "/held";
    while !RECEIVED.lock().unwrap().iter().any(has_come) {
        assert!(start.elapsed() < LONG, "the server got no request");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The website didn't know the person when it got the request.
#[test]
fn a_late_answer_does_not_replace_what_came_back() {
    let stranger = "held?new=1&id=stranger;HttpOnly;Max-Age=1000";
    let deleted = "held?new=1&id=;Max-Age=0";
    for (number, (path, is_socket)) in [(stranger, false), (deleted, false), (stranger, true)]
        .iter()
        .enumerate()
    {
        let domain = format!("late{number}.example");
        let domain = domain.as_str();
        is_signed_in(domain);
        let held = HELD.lock().unwrap();
        let wait: Box<dyn Fn()> = if *is_socket {
            let (page, events) = socket(domain, path);
            Box::new(move || {
                let _page = &page;
                let event = events.recv_timeout(LONG).unwrap();
                let is_open = matches!(event, WebSocketNetworkEvent::ConnectionEstablished { .. });
                assert!(is_open);
            })
        } else {
            let answer = start(image(domain, path));
            Box::new(move || assert!(answer.recv_timeout(LONG).unwrap()))
        };
        wait_for_held(domain);
        assert_eq!(visit(domain, "page"), "id=known");
        drop(held);
        wait();
        assert_eq!(visit(domain, "later"), "id=known");
        assert_eq!(changes_of(domain), []);
        // The website knows the person now.
        visit(domain, "out?id=;Max-Age=0");
        assert_eq!(changes_of(domain), [None]);
    }
}

#[test]
fn a_saved_sign_in_replaces_all_cookies_for_a_stranger() {
    let domain = "stranger.example";
    let bytes = saved(domain, SIGNED_IN);
    when_asked(domain, || Load::Locked);
    let stranger = "a?id=stranger;HttpOnly;Max-Age=1000&session=stranger";
    assert_eq!(visit(domain, stranger), "");
    assert_eq!(
        sorted(&visit(domain, "b")),
        ["id=stranger", "session=stranger"]
    );
    // It isn't clear yet what this would replace.
    assert_eq!(changes_of(domain), []);

    when_asked(domain, move || Load::Saved(bytes.clone().into()));
    assert_eq!(visit(domain, "c"), "id=known");
    assert_eq!(changes_of(domain), []);
    assert_eq!(calls(domain), 3);
}

fn sorted(cookies: &str) -> Vec<&str> {
    let mut cookies: Vec<_> = cookies.split("; ").collect();
    cookies.sort();
    cookies
}

#[test]
fn only_sign_ins_are_worth_keeping() {
    let domain = "worth.example";
    for (path, cookies) in [
        "banner=1;Max-Age=1000",
        "session=1;HttpOnly",
        "banner=1;Max-Age=1000&session=1;HttpOnly",
        "gone=1;HttpOnly;Max-Age=0",
    ]
    .iter()
    .enumerate()
    {
        visit(domain, &format!("{path}?{cookies}"));
        assert_eq!(changes_of(domain), [], "{cookies}");
    }
    script_sets(url(domain, ""), "script=1;HttpOnly;Max-Age=1000");
    script_reads(url(domain, ""));
    assert_eq!(changes_of(domain), []);

    // Then the others with an expiry date come with it, but not the ones for this session.
    let all = format!("{SIGNED_IN}&banner=1;Max-Age=1000&session=1");
    let bytes = saved(domain, &all);
    let bytes = String::from_utf8_lossy(&bytes);
    assert!(bytes.contains("known") && bytes.contains("banner"));
    assert!(!bytes.contains("session"));
}

#[test]
fn signing_out_removes_what_was_saved() {
    let domain = "out.example";
    visit(domain, &format!("in?{SIGNED_IN}&banner=1;Max-Age=1000"));
    assert!(last_change(domain).unwrap().is_some());
    visit(domain, "out?id=;Max-Age=0");
    assert_eq!(changes_of(domain), [None]);
    // Nothing is saved now, so there is nothing to remove.
    visit(domain, "later?banner=2;Max-Age=1000");
    assert_eq!(changes_of(domain), []);

    // The browser deletes cookies in several ways.
    let domain = "deleted.example";
    let address = url(domain, "");
    let (sender, _deleted) = generic_channel::channel().unwrap();
    let messages = [
        CoreResourceMsg::DeleteCookie(address.clone(), "id".into()),
        CoreResourceMsg::DeleteCookies(Some(address.clone()), None),
        CoreResourceMsg::DeleteCookiesForSites(vec![domain.into()], sender),
    ];
    for (number, message) in messages.into_iter().enumerate() {
        visit(domain, &format!("{number}?{SIGNED_IN}"));
        assert!(last_change(domain).unwrap().is_some());
        send(message);
        script_reads(address.clone());
        assert_eq!(changes_of(domain), [None], "{number}");
    }
}

#[test]
fn the_person_can_have_a_website_forgotten() {
    let domain = "forgotten.example";
    visit(domain, &format!("in?{SIGNED_IN}"));
    assert!(last_change(domain).unwrap().is_some());
    forget(Some(domain));
    assert_eq!(changes_of(domain), [None]);
    assert_eq!(visit(domain, "later"), "");
    assert_eq!(changes_of(domain), []);

    // What is saved doesn't come back either if nobody has opened the website yet.
    let domain = "unvisited.example";
    is_signed_in(domain);
    forget(Some(domain));
    assert_eq!(changes_of(domain), [None]);
    assert_eq!(visit(domain, "first"), "");
    assert_eq!(calls(domain), 0);

    // The address bar has brackets around such an address.
    let address = url("[2001:db8::1]", "");
    script_sets(address.clone(), "id=1;Max-Age=1000");
    assert!(script_reads(address.clone()).is_some());
    forget(Some("[2001:db8::1]"));
    assert_eq!(script_reads(address), None);
}

#[test]
fn only_real_changes_have_to_be_saved() {
    let domain = "same.example";
    let mut headers = HeaderMap::new();
    headers.typed_insert(Expires::from(SystemTime::now() + LONG * 1000));
    let date = headers["expires"].to_str().unwrap().replace(' ', "%20");
    let first = format!("id=known;HttpOnly;Expires={date}");
    let second = format!("other=1;Expires={date}");
    visit(domain, &format!("a?{first}&{second}"));
    assert!(last_change(domain).unwrap().is_some());
    // The same ones in another order, and one that isn't kept.
    visit(domain, &format!("b?{second}&{first}&session=1"));
    script_reads(url(domain, ""));
    assert_eq!(changes_of(domain), []);

    script_sets(url(domain, ""), "script=1;Max-Age=1000");
    script_reads(url(domain, ""));
    assert!(last_change(domain).unwrap().is_some());
    visit(domain, &format!("c?{second}&script=;Max-Age=0"));
    assert!(last_change(domain).unwrap().is_some());
}

#[test]
fn what_could_not_be_saved_comes_again() {
    let domain = "failed.example";
    visit(domain, &format!("in?{SIGNED_IN}"));
    let first = last_change(domain).unwrap();
    assert!(first.is_some());
    not_saved([domain.to_owned(), "unknown.example".into()]);
    assert_eq!(changes_of(domain), [first]);
    assert_eq!(changes_of(domain), []);

    visit(domain, "out?id=;Max-Age=0");
    for _ in 0..2 {
        assert_eq!(changes_of(domain), [None]);
        not_saved([domain.to_owned()]);
    }
}

#[test]
fn an_unsettled_domain_waits() {
    let domain = "waits.example";
    when_asked(domain, || Load::Locked);
    visit(domain, &format!("in?{SIGNED_IN}"));
    not_saved([domain.to_owned()]);
    assert_eq!(changes_of(domain), []);
    when_asked(domain, || Load::Nothing);
    visit(domain, "later");
    assert!(last_change(domain).unwrap().is_some());
}

#[test]
fn expired_cookies_do_not_come_back() {
    let domain = "expiry.example";
    let twin = "expiry.invalid";
    // On a very slow computer, it can expire before anybody has looked.
    let bytes = (0..)
        .find_map(|number| {
            visit(twin, &format!("{number}?id=known;HttpOnly;Max-Age=2"));
            last_change(twin).flatten()
        })
        .unwrap();
    std::thread::sleep(Duration::from_secs(3));
    visit(twin, "later");
    assert_eq!(changes_of(twin), [None]);

    // It doesn't replace one that is still good either, also if something else is left.
    let expired: Vec<Saved> = postcard::from_bytes(&for_the_other(&bytes)).unwrap();
    let saved: Vec<_> = (expired.into_iter())
        .chain([saved_cookie("banner", domain)])
        .collect();
    let bytes = postcard::to_allocvec(&saved).unwrap();
    when_asked(domain, || Load::Locked);
    visit(domain, "a?id=new;HttpOnly;Max-Age=1000");
    when_asked(domain, move || Load::Saved(bytes.clone().into()));
    assert_eq!(visit(domain, "b"), "id=new");
    assert!(last_change(domain).unwrap().is_some());
}

#[test]
fn any_bytes_are_safe() {
    let good = saved(
        "other.example",
        &format!("{SIGNED_IN}&b=2;Max-Age=1000;SameSite=Lax"),
    );
    let mut broken = vec![
        good.clone(),
        vec![],
        vec![255; 100],
        [&good[..], b"x"].concat(),
    ];
    for step in 0..(BROKEN - broken.len()) / 2 {
        let place = step * good.len() / (BROKEN / 2);
        broken.push(good[..place].to_vec());
        let mut changed = good.clone();
        changed[place] ^= 0x55;
        broken.push(changed);
    }
    for (number, bytes) in broken.into_iter().enumerate() {
        let domain = format!("broken{number}.example");
        when_asked(&domain, move || Load::Saved(bytes.clone().into()));
        // They are of another domain in any case.
        assert_eq!(visit(&domain, ""), "");
        assert_eq!(visit(&domain, "later"), "");
        assert_eq!(calls(&domain), 1);
        assert_eq!(changes_of(&domain), [None]);
    }
}

#[test]
fn cookies_keep_their_flags() {
    let (domain, twin) = ("flags.example", "flags.invalid");
    visit(
        twin,
        "a?whole=1;Domain=flags.invalid;HttpOnly;Max-Age=1000&own=1;Max-Age=1000",
    );
    visit(twin, "b/c/set?path=1;SameSite=Lax;HttpOnly;Max-Age=1000");
    script_sets(https(twin), "secure=1;Secure;SameSite=Strict;Max-Age=1000");
    script_reads(https(twin));
    let bytes = for_the_other(&last_change(twin).unwrap().unwrap());
    when_asked(domain, move || Load::Saved(bytes.clone().into()));

    assert_eq!(sorted(&visit(domain, "")), ["own=1", "whole=1"]);
    assert_eq!(visit("www.flags.example", ""), "whole=1");
    assert_eq!(
        sorted(&visit(domain, "b/c/d")),
        ["own=1", "path=1", "whole=1"]
    );
    assert_eq!(sorted(&visit(domain, "b/d")), ["own=1", "whole=1"]);
    let read = script_reads(https(domain)).unwrap();
    assert_eq!(sorted(&read), ["own=1", "secure=1"]);
    // They are the same as before in every other way too.
    assert_eq!(changes_of(domain), []);
}

/// A cookie the way it's saved, with the fields in the same order as in `sign_ins.rs`.
#[derive(Deserialize, Serialize)]
struct Saved {
    name: String,
    value: String,
    domain: String,
    path: String,
    host_only: bool,
    secure: Option<bool>,
    http_only: Option<bool>,
    partitioned: Option<bool>,
    same_site: Option<usize>,
    created: SystemTime,
    expires: SystemTime,
}

/// A cookie that a website could have set.
fn saved_cookie(name: &str, domain: &str) -> Saved {
    let now = SystemTime::now();
    Saved {
        name: name.into(),
        value: "1".into(),
        domain: domain.into(),
        path: "/".into(),
        host_only: true,
        secure: Some(true),
        http_only: None,
        partitioned: None,
        same_site: None,
        created: now,
        expires: now + LONG * 1000,
    }
}

/// What a script can read at the host after its first page, if this was saved together with a
/// sign-in, which it can't read.
fn restore(host: &str, domain: &str, cookies: Vec<Saved>) -> String {
    let sign_in = Saved {
        http_only: Some(true),
        ..saved_cookie("sign-in", host)
    };
    let cookies: Vec<_> = cookies.into_iter().chain([sign_in]).collect();
    let bytes = postcard::to_allocvec(&cookies).unwrap();
    when_asked(domain, move || Load::Saved(bytes.clone().into()));
    // The cookies come back even if no server is there.
    start(page(host, "")).recv_timeout(LONG).unwrap();
    script_reads(https(host)).unwrap_or_default()
}

fn https(host: &str) -> ServoUrl {
    ServoUrl::parse(&format!("https://{host}/")).unwrap()
}

/// The rules can change after a cookie was saved.
#[test]
fn saved_cookies_follow_the_rules_for_new_ones() {
    let domain = "rules.example";
    let good = |name: &str| saved_cookie(name, domain);
    let other = |change: fn(&mut Saved)| {
        let mut cookie = good("other");
        change(&mut cookie);
        cookie
    };
    let plain = other(|cookie| {
        cookie.name = "plain".into();
        cookie.secure = None;
        // Later than a cookie can say, if the system knows such a time. All end after 400 days.
        let late = cookie.expires.checked_add(Duration::from_secs(1 << 50));
        cookie.expires = late.unwrap_or(cookie.expires + LONG * 1_000_000);
    });
    let cookies = vec![
        good("__Host-good"),
        good("__Secure-good"),
        plain,
        other(|cookie| cookie.name = "a\nb".into()),
        other(|cookie| cookie.value = "a\nb".into()),
        other(|cookie| cookie.value = "x".repeat(5000)),
        other(|cookie| cookie.domain = "".into()),
        other(|cookie| cookie.domain = "a b.rules.example".into()),
        other(|cookie| cookie.domain = "x.".repeat(200) + "rules.example"),
        other(|cookie| cookie.domain = "rules.invalid".into()),
        other(|cookie| (cookie.domain, cookie.host_only) = ("example".into(), false)),
        other(|cookie| (cookie.name, cookie.secure) = ("__Secure-other".into(), None)),
        other(|cookie| (cookie.name, cookie.secure) = ("__Host-other".into(), None)),
        other(|cookie| (cookie.name, cookie.host_only) = ("__Host-other".into(), false)),
        other(|cookie| (cookie.name, cookie.path) = ("__Host-other".into(), "/a".into())),
    ];
    let read = restore(domain, domain, cookies);
    let good = ["__Host-good=1", "__Secure-good=1", "plain=1"];
    assert_eq!(sorted(&read), good);
    // Only the one without `Secure` goes through a connection that others can read.
    assert_eq!(visit(domain, "later"), "plain=1");

    let bytes = last_change(domain).unwrap().unwrap();
    let left: Vec<Saved> = postcard::from_bytes(&bytes).unwrap();
    assert_eq!(left.len(), 4);
    let longest = SystemTime::now() + Duration::from_secs(400 * 24 * 60 * 60);
    assert!(left.iter().all(|cookie| cookie.expires <= longest));
}

/// Many people have a website of their own there.
#[test]
fn saved_cookies_are_never_for_a_shared_domain() {
    let shared = || Saved {
        host_only: false,
        ..saved_cookie("shared", "github.io")
    };
    let (own, person) = (saved_cookie("own", "person.github.io"), "person.github.io");
    assert_eq!(restore(person, person, vec![shared(), own]), "own=1");
    // The domain itself can have cookies, but they are for nobody else.
    assert_eq!(
        restore("github.io", "github.io", vec![shared()]),
        "shared=1"
    );
    assert_eq!(script_reads(https(person)).unwrap(), "own=1");
}

/// Anybody can have endless ones, and each would count as a website of its own.
#[test]
fn addresses_of_computers_are_not_kept() {
    for (domain, host) in [("127.0.0.1", "127.0.0.1"), ("::1", "[::1]")] {
        let hidden = saved_cookie("hidden", host);
        assert_eq!(restore(host, domain, vec![hidden]), "", "{host}");
        script_sets(https(host), "script=1;Max-Age=1000");
        assert_eq!(script_reads(https(host)).unwrap(), "script=1");
        assert_eq!((calls(domain), changes_of(domain)), (0, vec![]));
    }
}

/// Somebody in the same network can answer for the website, but only without encryption. The
/// website would take their cookie for the saved one, and the person would use their account.
#[test]
fn nobody_can_plant_a_cookie_beside_a_saved_one() {
    let domain = "planted.example";
    when_asked(domain, || Load::Locked);
    // The website itself can have both kinds.
    let plain = Saved {
        path: "/account/x/plain".into(),
        secure: None,
        ..saved_cookie("id", domain)
    };
    let subdomain = format!("www.{domain}");
    let planted = format!(
        "id=theirs;Max-Age=1000&id=theirs;Path=/account;Max-Age=1000\
         &id=theirs;Domain={domain};Path=/account/x;Max-Age=1000"
    );
    visit(domain, &format!("account/a?{planted}"));
    visit(&subdomain, &format!("account/a?{planted}"));
    assert!(visit(domain, "account/x/b").contains("id=theirs"));

    let own = Saved {
        host_only: false,
        ..saved_cookie("id", domain)
    };
    assert_eq!(restore(domain, domain, vec![plain, own]), "id=1");
    for host in [domain, subdomain.as_str()] {
        let read = script_reads(https(host).join("account/x/").unwrap()).unwrap();
        assert_eq!(read, "id=1", "{host}");
    }
    let read = script_reads(https(domain).join("account/x/plain").unwrap()).unwrap();
    assert_eq!(sorted(&read), ["id=1", "id=1"]);
}

#[test]
fn private_browsing_takes_no_part() {
    let domain = "private.example";
    is_signed_in(domain);
    let visit = |path: &str| {
        let answer = start_in(&NETWORK.private, page(domain, path));
        assert!(answer.recv_timeout(LONG).unwrap());
        cookies_at(domain, path.split('?').next().unwrap())
    };
    assert_eq!(visit("a?id=private;HttpOnly;Max-Age=1000"), "");
    assert_eq!(visit("b"), "id=private");
    assert_eq!(calls(domain), 0);
    assert_eq!(changes_of(domain), []);
}

/// `load` waits for an answer from the test. The first channel says when it does.
fn waits_for_the_person(domain: &str) -> (Receiver<()>, std::sync::mpsc::Sender<Load>) {
    let (asked, is_asked) = channel();
    let (answer, answers) = channel();
    when_asked(domain, move || {
        asked.send(()).unwrap();
        answers.recv_timeout(LONG).unwrap()
    });
    (is_asked, answer)
}

#[test]
fn one_question_is_enough_and_holds_up_nobody_else() {
    let domain = "once.example";
    let bytes = saved(domain, SIGNED_IN);
    visit("other.example", "before");
    let (is_asked, person) = waits_for_the_person(domain);
    let first = start(page(domain, "a"));
    is_asked.recv_timeout(LONG).unwrap();
    let second = start(page(domain, "b"));

    // Neither images of the same website, nor other websites that were open before, nor the thread
    // that all messages go through.
    let image = start(image("www.once.example", "c"));
    assert!(image.recv_timeout(LONG).unwrap());
    visit("other.example", "meanwhile");
    script_sets(url(domain, ""), "id=stranger");
    assert_eq!(script_reads(url(domain, "")).unwrap(), "id=stranger");
    assert_eq!(changes_of(domain), []);

    person.send(Load::Saved(bytes.into())).unwrap();
    for answer in [first, second] {
        assert!(answer.recv_timeout(LONG).unwrap());
    }
    assert_eq!(cookies_at(domain, "a"), "id=known");
    assert_eq!(cookies_at(domain, "b"), "id=known");
    assert_eq!(calls(domain), 1);
}

/// Otherwise the page that leads there could see for which websites there is something.
#[test]
fn only_a_page_that_was_chosen_waits_for_the_person() {
    let (is_asked, person) = waits_for_the_person("chosen.example");
    let chosen = start(page("chosen.example", ""));
    is_asked.recv_timeout(LONG).unwrap();
    let domain = "led.example";
    when_asked(domain, || Load::Locked);
    let led = start(page_by_itself(domain, "a"));
    assert!(led.recv_timeout(LONG).unwrap());
    person.send(Load::Nothing).unwrap();
    assert!(chosen.recv_timeout(LONG).unwrap());

    // The question isn't lost.
    is_signed_in(domain);
    assert_eq!(visit(domain, "b"), "id=known");
    assert_eq!(may_ask(domain), [false, true]);
    assert_eq!(may_ask("chosen.example"), [true]);
}

#[test]
fn a_slow_answer_does_not_bring_back_what_is_gone() {
    let domain = "slow.example";
    let bytes = saved(domain, SIGNED_IN);
    let (is_asked, person) = waits_for_the_person(domain);
    let chosen = start(page(domain, "a"));
    is_asked.recv_timeout(LONG).unwrap();
    let same = bytes.clone();
    when_asked(domain, move || Load::Saved(same.clone().into()));
    let led = start(page_by_itself(domain, "out?id=;Max-Age=0"));
    assert!(led.recv_timeout(LONG).unwrap());
    assert_eq!(cookies_at(domain, "out"), "id=known");
    person.send(Load::Saved(bytes.into())).unwrap();
    assert!(chosen.recv_timeout(LONG).unwrap());
    assert_eq!(cookies_at(domain, "a"), "");
    assert_eq!(changes_of(domain), [None]);
}

/// The website itself always gets the one that is only for its main host.
#[test]
fn a_subdomain_cannot_replace_the_cookie_of_the_main_host() {
    let domain = "main.example";
    let subdomain = format!("www.{domain}");
    visit(domain, "in?id=own;HttpOnly;Max-Age=1000");
    visit(
        &subdomain,
        &format!("set?id=theirs;Domain={domain};HttpOnly;Max-Age=1000"),
    );
    let both = ["id=own", "id=theirs"];
    assert_eq!(sorted(&visit(domain, "a")), both);
    let kept = last_change(domain).unwrap().unwrap();
    let kept: Vec<Saved> = postcard::from_bytes(&kept).unwrap();
    let kept: Vec<_> = kept.iter().map(|cookie| cookie.host_only).collect();
    assert_eq!(kept, [false, true]);
}

#[test]
fn many_waiting_pages_hold_up_nobody_else() {
    let person = Arc::new(Mutex::new(()));
    let is_away = person.lock().unwrap();
    let pages: Vec<_> = (0..MANY)
        .map(|number| {
            let domain = format!("many{number}.example");
            let person = person.clone();
            when_asked(&domain, move || {
                drop(person.lock());
                Load::Nothing
            });
            start(page(&domain, ""))
        })
        .collect();
    std::thread::sleep(MOMENT);
    let image = start(image("crowd.example", ""));
    assert!(image.recv_timeout(LONG).unwrap());
    drop(is_away);
    for page in pages {
        assert!(page.recv_timeout(LONG).unwrap());
    }
}

#[test]
fn a_page_can_go_away_while_the_person_is_asked() {
    let domain = "gone.example";
    let bytes = saved(domain, SIGNED_IN);
    let (is_asked, person) = waits_for_the_person(domain);
    let cancelled = page(domain, "cancelled");
    let id: RequestId = cancelled.id;
    let cancelled = start(cancelled);
    is_asked.recv_timeout(LONG).unwrap();
    let waits = start(page(domain, "waits"));
    send(CoreResourceMsg::Cancel(vec![id]));
    assert!(!cancelled.recv_timeout(LONG).unwrap());
    std::thread::sleep(MOMENT);

    // The answer still counts for the others, and nobody asks again.
    person.send(Load::Saved(bytes.into())).unwrap();
    assert!(waits.recv_timeout(LONG).unwrap());
    assert_eq!(cookies_at(domain, "waits"), "id=known");
    assert_eq!(calls(domain), 1);
    let received = RECEIVED.lock().unwrap();
    assert!(received.iter().all(|(_, path, _)| path != "/cancelled"));
}

#[test]
fn nobody_waits_for_ever_if_the_place_breaks() {
    let domain = "panic.example";
    when_asked(domain, || panic!("on purpose"));
    let answers = [start(page(domain, "a")), start(page(domain, "b"))];
    for answer in answers {
        assert!(answer.recv_timeout(LONG).unwrap());
    }
}

fn ends_the_network() -> bool {
    std::env::var_os("ENDS_THE_NETWORK").is_some()
}

/// This ends the network code, so it runs in a process of its own.
#[test]
fn the_last_save_comes_after_the_end() {
    let name = "the_last_save_comes_after_the_end";
    if !ends_the_network() {
        let mut own = Command::new(std::env::current_exe().unwrap());
        own.args([name, "--exact"]).env("ENDS_THE_NETWORK", "1");
        assert!(own.status().unwrap().success());
        return;
    }
    visit("last.example", &format!("in?{SIGNED_IN}"));
    let (sender, ended) = generic_channel::oneshot().unwrap();
    send(CoreResourceMsg::Exit(sender));
    ended.recv().unwrap();
    NETWORK.runtime.lock().unwrap().shutdown();
    assert!(last_change("last.example").unwrap().is_some());
}
