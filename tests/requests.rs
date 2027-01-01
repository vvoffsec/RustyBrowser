//! Tests of our changed copy of `servo-net`: where a request ends only depends on what is really
//! sent, whatever a page process says about it, and no server can stop or fill the network code,
//! which all sites share.

use std::collections::VecDeque;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Barrier, LazyLock, Mutex};
use std::time::{Duration, Instant};

use content_security_policy::{CspList, PolicyDisposition, PolicySource};
use embedder_traits::{EventLoopWaker, GenericEmbedderProxy};
use headers::{HeaderMapExt, SecWebsocketAccept, SecWebsocketKey};
use http::header::{
    AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE, IF_NONE_MATCH, RANGE, TRANSFER_ENCODING,
};
use http::{HeaderMap, HeaderValue, Method, Response};
use ipc_channel::ipc::{self, IpcReceiver};
use ipc_channel::router::ROUTER;
use net::blocker::{self, Blocker, Later, Load, Style};
use net::cookie::ServoCookie;
use net::cookie_storage::CookieStorage;
use net::hsts::HstsEntry;
use net::http_loader::serialize_origin;
use net::protocols::ProtocolRegistry;
use net::resource_thread::new_resource_threads;
use net::same_site::{APART, Asker, PERSON};
use net_traits::blob_url_store::{BlobBuf, UrlWithBlobClaim};
use net_traits::filemanager_thread::{FileManagerThreadMsg, ReadFileProgress};
use net_traits::policy_container::PolicyContainer;
use net_traits::pub_domains::Site;
use net_traits::request::{
    BodyChunkRequest, BodyChunkResponse, BodySource, CacheMode, CredentialsMode, Destination,
    InsecureRequestsPolicy, Origin, RedirectMode, Referrer, RequestBody, RequestBuilder,
    RequestClient, RequestMode,
};
use net_traits::{
    CookieSource, CoreResourceMsg, CoreResourceThread, FetchChannels, FetchResponseMsg,
    IncludeSubdomains, MessageData, WebSocketDomAction, WebSocketNetworkEvent, cancel_async_fetch,
    fetch_async,
};
use profile_traits::generic_callback::GenericCallback as ProfiledCallback;
use rustls::crypto::SupportedKxGroup;
use rustls::crypto::aws_lc_rs::kx_group::{
    SECP256R1, SECP256R1MLKEM768, SECP384R1, SECP384R1MLKEM1024, X25519, X25519MLKEM768,
};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use rustls::{HandshakeKind, NamedGroup, ServerConfig};
// Brings the list of domains that are shared by several people.
use servo as _;
use servo_base::generic_channel::{self, GenericSharedMemory, LazyCallback, lazy_callback};
use servo_base::id::{TEST_PIPELINE_ID, TEST_WEBVIEW_ID, WebViewId};
use servo_url::{Host, ImmutableOrigin, ServoUrl};
use tokio_rustls::TlsAcceptor;
use url::Url;

/// Long enough for a slow and busy computer.
const LONG: Duration = Duration::from_secs(60);

/// Much less than it takes to compare each part of a long header with all others.
const QUICK: Duration = Duration::from_secs(5);

#[derive(Clone)]
struct NoWaker;

impl EventLoopWaker for NoWaker {
    fn clone_box(&self) -> Box<dyn EventLoopWaker> {
        Box::new(self.clone())
    }

    fn wake(&self) {}
}

/// The network code can only start once in each process.
static NETWORK: LazyLock<Mutex<CoreResourceThread>> = LazyLock::new(|| {
    let (threads, _, runtime) = new_resource_threads(
        None,
        profile_traits::time::ProfilerChan(None),
        profile_traits::mem::ProfilerChan(generic_channel::channel().unwrap().0),
        GenericEmbedderProxy {
            sender: crossbeam_channel::unbounded().0,
            event_loop_waker: Box::new(NoWaker),
        },
        None,
        None,
        // The TLS server of these tests has a certificate that nobody signed.
        true,
        Arc::new(ProtocolRegistry::with_internal_protocols()),
    );
    std::mem::forget(runtime);
    Mutex::new(threads.core_thread)
});

/// A body that says it has a certain length, and then sends `text` and `last` when it's asked for
/// the first part. Without `last` it goes away, like a page process that ends.
fn body(
    source: BodySource,
    announced: Option<usize>,
    text: &'static str,
    last: Option<BodyChunkResponse>,
) -> RequestBody {
    let (sender, receiver) = ipc::channel().unwrap();
    let mut last = last;
    ROUTER.add_typed_route(
        receiver,
        Box::new(move |message| {
            if let Ok(BodyChunkRequest::Connect(answers)) = message {
                let text = GenericSharedMemory::from_bytes(text.as_bytes());
                answers.send(BodyChunkResponse::Chunk(text)).unwrap();
                if let Some(last) = last.take() {
                    answers.send(last).unwrap();
                }
            }
        }),
    );
    RequestBody::new(sender, source, announced)
}

fn whole_body(text: &'static str) -> RequestBody {
    let last = Some(BodyChunkResponse::Done);
    body(BodySource::Object, Some(text.len()), text, last)
}

/// A body of `count` pieces of this size, which are each sent when they are asked for. It can be
/// sent again. Also returns how often it was asked, and a channel that closes with the body.
fn pieces(
    source: BodySource,
    announced: Option<usize>,
    size: usize,
    count: usize,
) -> (RequestBody, Arc<AtomicUsize>, Receiver<()>) {
    let (sender, receiver) = ipc::channel().unwrap();
    let asked = Arc::new(AtomicUsize::new(0));
    let (open, closed) = channel();
    send_pieces(receiver, size, count, asked.clone(), open);
    (RequestBody::new(sender, source, announced), asked, closed)
}

fn send_pieces(
    receiver: IpcReceiver<BodyChunkRequest>,
    size: usize,
    count: usize,
    asked: Arc<AtomicUsize>,
    open: Sender<()>,
) {
    let mut answers = None;
    let mut left = count;
    ROUTER.add_typed_route(
        receiver,
        Box::new(move |message| match message.unwrap() {
            BodyChunkRequest::Connect(sender) => answers = Some(sender),
            BodyChunkRequest::Extract(receiver) => {
                send_pieces(receiver, size, count, asked.clone(), open.clone());
            }
            BodyChunkRequest::Chunk => {
                asked.fetch_add(1, Ordering::Relaxed);
                let answer = if left == 0 {
                    BodyChunkResponse::Done
                } else {
                    left -= 1;
                    BodyChunkResponse::Chunk(GenericSharedMemory::from_vec(vec![b'a'; size]))
                };
                let _ = answers.as_ref().unwrap().send(answer);
            }
        }),
    );
}

/// A request from a page of `site`.
fn request(port: u16, path: &str, site: &str) -> RequestBuilder {
    let url = ServoUrl::parse(&format!("http://127.0.0.1:{port}/{path}")).unwrap();
    let origin = ServoUrl::parse(site).unwrap().origin();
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
    let url = UrlWithBlobClaim::from_url_without_having_claimed_blob(url);
    RequestBuilder::new(None, url, Referrer::NoReferrer)
        .method(Method::POST)
        .origin(origin)
        .client(client)
        .credentials_mode(CredentialsMode::Include)
}

/// What a page gets to see.
#[derive(Default)]
struct Answer {
    /// How the encryption of the connection was agreed on.
    key_exchange: Option<NamedGroup>,
    is_ok: bool,
    headers: HeaderMap,
    length: usize,
}

fn start(request: RequestBuilder) -> Receiver<Answer> {
    let (sender, results) = channel();
    let mut answer = Answer::default();
    let callback = move |message| match message {
        FetchResponseMsg::ProcessResponse(_, Ok(metadata)) => {
            // The checkpoint throws away what comes before the head.
            answer.length = 0;
            let headers = metadata.metadata().headers.clone();
            answer.headers = headers.map(|headers| headers.into_inner()).unwrap();
            let tls = metadata.metadata().tls_security_info.as_ref();
            answer.key_exchange = tls.and_then(|tls| Some(tls.kea_group_name.as_ref()?.0));
        }
        FetchResponseMsg::ProcessResponseChunk(_, chunk) => answer.length += chunk.len(),
        FetchResponseMsg::ProcessResponseEOF(_, result, _) => {
            answer.is_ok = result.is_ok();
            let _ = sender.send(std::mem::take(&mut answer));
        }
        _ => {}
    };
    fetch_async(&NETWORK.lock().unwrap(), request, None, Box::new(callback));
    results
}

/// Whether the server answered.
fn send(request: RequestBuilder) -> bool {
    start(request).recv_timeout(LONG).unwrap().is_ok
}

fn get(port: u16, path: &str, site: &str) -> RequestBuilder {
    request(port, path, site).method(Method::GET)
}

/// Which connection a request came on, its path and its body.
type Received = (usize, String, String);

/// Answers every request as soon as it has the headers, and keeps the connection.
fn serve() -> (u16, Receiver<Received>) {
    serve_with(|_, connection| connection.write_all(&answer_with("", "")))
}

/// An answer with these headers, each with its line end.
fn answer_with(headers: &str, body: &str) -> Vec<u8> {
    let length = body.len();
    format!("HTTP/1.1 200 OK\r\n{headers}Content-Length: {length}\r\n\r\n{body}").into_bytes()
}

/// Gets the lines of a request in lower case, and answers it.
trait Answers: Fn(&[String], &mut TcpStream) -> io::Result<()> + Send + Sync + 'static {}
impl<F: Fn(&[String], &mut TcpStream) -> io::Result<()> + Send + Sync + 'static> Answers for F {}

fn serve_with(answers: impl Answers) -> (u16, Receiver<Received>) {
    let answers = Arc::new(answers);
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = server.local_addr().unwrap().port();
    let (sender, requests) = channel();
    std::thread::spawn(move || {
        for (number, connection) in server.incoming().enumerate() {
            let (sender, answers) = (sender.clone(), answers.clone());
            std::thread::spawn(move || answer(number, connection.unwrap(), &sender, &*answers));
        }
    });
    (port, requests)
}

/// Ends when a request or the connection breaks off.
fn answer(
    number: usize,
    mut connection: TcpStream,
    requests: &Sender<Received>,
    answers: &impl Answers,
) -> Option<()> {
    let mut reader = BufReader::new(connection.try_clone().unwrap());
    loop {
        let mut head = Vec::new();
        while head.last().is_none_or(|line: &String| line != "\r\n") {
            let mut line = String::new();
            if reader.read_line(&mut line).ok()? == 0 {
                return None;
            }
            head.push(line.to_lowercase());
        }
        if let Err(error) = answers(&head, &mut connection) {
            eprintln!("Answer {number} broke off: {error}");
            return None;
        }
        let header = |name: &str| head.iter().find_map(|line| line.strip_prefix(name));
        let mut body = String::new();
        if header("transfer-encoding:").is_some() {
            while !body.ends_with("0\r\n\r\n") {
                if reader.read_line(&mut body).ok()? == 0 {
                    return None;
                }
            }
        } else if let Some(length) = header("content-length:") {
            let mut bytes = vec![0; length.trim().parse().unwrap()];
            reader.read_exact(&mut bytes).ok()?;
            body = String::from_utf8(bytes).unwrap();
        }
        let path = head[0].split(' ').nth(1)?.to_owned();
        requests.send((number, path, body)).ok()?;
    }
}

const SITE: &str = "http://a.example";

#[test]
fn a_request_has_the_length_that_it_announces() {
    let done = || Some(BodyChunkResponse::Done);
    for (announced, text, last) in [
        (Some(9), "", done()),
        (Some(9), "short", done()),
        (Some(3), "longer", done()),
        (Some(0), "longer", done()),
        (None, "unknown", done()),
        (Some(9), "short", Some(BodyChunkResponse::Error)),
        (Some(9), "short", None),
    ] {
        let (port, requests) = serve();
        let wrong = body(BodySource::Object, announced, text, last);
        let wrong = request(port, "wrong", SITE).body(Some(wrong));
        assert!(!send(wrong), "{announced:?} {text}");
        assert!(send(
            request(port, "next", SITE).body(Some(whole_body("text")))
        ));
        let next = requests.recv_timeout(LONG).unwrap();
        assert_eq!((next.1.as_str(), next.2.as_str()), ("/next", "text"));
    }
}

#[test]
fn a_body_in_pieces_has_the_length_that_it_announces() {
    let (port, requests) = serve();
    for (announced, is_right) in [
        (3001, false),
        (3000, true),
        (2500, false),
        // Only what comes after the end is too much here.
        (2000, false),
    ] {
        let (body, ..) = pieces(BodySource::Object, Some(announced), 1000, 3);
        let sent = send(request(port, "pieces", SITE).body(Some(body)));
        assert_eq!(sent, is_right, "{announced}");
        assert!(send(
            request(port, "next", SITE).body(Some(whole_body("text")))
        ));
        if is_right {
            let (_, path, body) = requests.recv_timeout(LONG).unwrap();
            assert_eq!((path.as_str(), body.len()), ("/pieces", 3000));
        }
        let (_, path, body) = requests.recv_timeout(LONG).unwrap();
        assert_eq!((path.as_str(), body.as_str()), ("/next", "text"));
    }
}

/// Bodies whose length is announced, and those that say it at the end.
const BODY_KINDS: [(BodySource, Option<usize>); 2] = [
    (BodySource::Object, Some(usize::MAX >> 1)),
    (BodySource::Null, None),
];

#[test]
fn a_page_is_only_asked_for_what_the_server_takes() {
    for (source, announced) in BODY_KINDS {
        // The system accepts the connection, but nobody reads from it.
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = server.local_addr().unwrap().port();
        let (body, asked, _closed) = pieces(source, announced, 64 * 1024, 3000);
        let _results = start(request(port, "", SITE).body(Some(body)));
        let mut last = 0;
        loop {
            std::thread::sleep(Duration::from_secs(1));
            let now = asked.load(Ordering::Relaxed);
            if now > 0 && now == last {
                break;
            }
            last = now;
        }
        assert!(last < 1000, "{last}");
    }
}

#[test]
fn a_large_chunk_is_only_taken_as_the_server_reads() {
    let _alone = SPACE.lock();
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = server.local_addr().unwrap().port();
    let (body, asked, _closed) = pieces(BodySource::Object, Some(80 * MB), 40 * MB, 2);
    let results = start(request(port, "", SITE).body(Some(body)));
    let mut connection = server.accept().unwrap().0;
    std::thread::sleep(Duration::from_secs(2));
    // The first chunk isn't gone yet.
    assert_eq!(asked.load(Ordering::Relaxed), 1);
    let mut all = Vec::new();
    while !all.ends_with(b"\r\n\r\n") {
        all.push(0);
        let last = all.len() - 1;
        connection.read_exact(&mut all[last..]).unwrap();
    }
    let read = io::copy(&mut (&connection).take(80 * MB as u64), &mut io::sink());
    assert_eq!(read.unwrap(), 80 * MB as u64);
    connection.write_all(&answer_with("", "")).unwrap();
    assert!(results.recv_timeout(LONG).unwrap().is_ok);
}

/// The page's end of a WebSocket.
type Socket = (
    LazyCallback<WebSocketDomAction>,
    Receiver<WebSocketNetworkEvent>,
);

/// Asks for a WebSocket at the address of the request.
fn ask_for_socket(mut request: RequestBuilder) -> Socket {
    let mut url = request.url.url();
    url.as_mut_url().set_scheme("ws").unwrap();
    request.url = UrlWithBlobClaim::from_url_without_having_claimed_blob(url.clone());
    request.mode = RequestMode::WebSocket {
        protocols: vec![],
        original_url: url,
    };
    let (page, action_receiver) = lazy_callback();
    let (sender, events) = channel();
    let event_sender = ProfiledCallback::new(move |event| {
        let _ = sender.send(event.unwrap());
    });
    let channels = FetchChannels::WebSocket {
        event_sender: event_sender.unwrap(),
        action_receiver,
    };
    let message = CoreResourceMsg::Fetch(request, channels);
    NETWORK.lock().unwrap().send(message).unwrap();
    (page, events)
}

/// Opens a WebSocket to a server that accepts it, and returns the end of the server as well.
fn open_socket(
    site: &str,
) -> (
    LazyCallback<WebSocketDomAction>,
    Receiver<WebSocketNetworkEvent>,
    BufReader<TcpStream>,
) {
    open_socket_in_tab(site, site)
}

/// Opens it from a frame of `site` in a tab of another one.
fn open_socket_in_tab(
    site: &str,
    tab: &str,
) -> (
    LazyCallback<WebSocketDomAction>,
    Receiver<WebSocketNetworkEvent>,
    BufReader<TcpStream>,
) {
    // The checkpoint names the main page of a tab like this.
    let tab = Site::Tuple {
        scheme: String::new(),
        host: ServoUrl::parse(tab).unwrap().host().unwrap().to_owned(),
    };
    open_socket_in(site, tab)
}

fn open_socket_in(
    site: &str,
    tab: Site,
) -> (
    LazyCallback<WebSocketDomAction>,
    Receiver<WebSocketNetworkEvent>,
    BufReader<TcpStream>,
) {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut request = get(server.local_addr().unwrap().port(), "", site);
    request.client.as_mut().unwrap().network_partition_key = Some(tab);
    let (page, events) = ask_for_socket(request);

    let mut connection = BufReader::new(server.accept().unwrap().0);
    let mut headers = HeaderMap::new();
    loop {
        let mut line = String::new();
        connection.read_line(&mut line).unwrap();
        match line.trim().split_once(": ") {
            Some((name, value)) if name.eq_ignore_ascii_case("sec-websocket-key") => {
                headers.insert("sec-websocket-key", value.parse().unwrap());
            }
            _ if line == "\r\n" => break,
            _ => {}
        }
    }
    let key: SecWebsocketKey = headers.typed_get().unwrap();
    headers.typed_insert(SecWebsocketAccept::from(key));
    let accept = headers["sec-websocket-accept"].to_str().unwrap();
    write!(
        connection.get_mut(),
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Accept: {accept}\r\n\r\n"
    )
    .unwrap();
    let event = events.recv_timeout(LONG).unwrap();
    assert!(matches!(
        event,
        WebSocketNetworkEvent::ConnectionEstablished { .. }
    ));
    (page, events, connection)
}

fn binary(size: usize) -> WebSocketDomAction {
    WebSocketDomAction::SendMessage(MessageData::Binary(vec![b'a'; size]))
}

/// The first byte of the last frame of a message, and of a close frame.
const LAST: u8 = 0x80;
const CLOSE: u8 = LAST | 8;

/// Returns the first byte of the next frame that the page sends, and its data.
fn read_frame(server: &mut impl Read) -> io::Result<(u8, Vec<u8>)> {
    let mut head = [0; 2];
    server.read_exact(&mut head)?;
    let mut length = [0; 8];
    let long = match head[1] & 127 {
        126 => &mut length[6..],
        127 => &mut length[..],
        short => {
            length[7] = short;
            &mut []
        }
    };
    server.read_exact(long)?;
    let mut mask = [0; 4];
    server.read_exact(&mut mask)?;
    let mut data = vec![0; u64::from_be_bytes(length) as usize];
    server.read_exact(&mut data)?;
    for (byte, mask) in data.iter_mut().zip(mask.iter().cycle()) {
        *byte ^= mask;
    }
    Ok((head[0], data))
}

#[test]
fn a_socket_closes_if_too_much_waits_for_its_server() {
    let (page, events, mut server) = open_socket("http://floods.example");
    for _ in 0..4 {
        let _ = page.send(binary(40 * MB));
    }
    let event = events.recv_timeout(LONG).unwrap();
    assert!(matches!(event, WebSocketNetworkEvent::Fail), "{event:?}");
    let _ = io::copy(&mut server, &mut io::sink());

    // There's room again, but nothing stays long after the page is gone.
    let (page, _events, mut server) = open_socket("http://floods.example");
    page.send(binary(100 * MB)).unwrap();
    drop(page);
    std::thread::sleep(Duration::from_secs(15));
    let read = io::copy(&mut server, &mut io::sink());
    assert!(read.is_err() || read.unwrap() < 100 * MB as u64);
}

#[test]
fn a_frame_does_not_use_up_what_the_page_around_it_may_send() {
    let tab = "http://around.example";
    let (frame, _frame_events, _frame_server) = open_socket_in_tab("http://ad.example", tab);
    frame.send(binary(127 * MB)).unwrap();
    let (page, events, _server) = open_socket_in_tab(tab, tab);
    page.send(binary(100 * MB)).unwrap();
    let event = events.recv_timeout(Duration::from_secs(2));
    assert!(event.is_err(), "{event:?}");

    // Many frames together can't have more either, but each site can always send a little.
    let (frame, events, _server) = open_socket_in_tab("http://other-ad.example", tab);
    frame.send(binary(3 * MB)).unwrap();
    let event = events.recv_timeout(Duration::from_secs(2));
    assert!(!matches!(event, Ok(WebSocketNetworkEvent::Fail)));
    frame.send(binary(5 * MB)).unwrap();
    let event = events.recv_timeout(LONG).unwrap();
    assert!(matches!(event, WebSocketNetworkEvent::Fail), "{event:?}");
}

/// A page can open many of them, and each one has a process with a partition of its own.
#[test]
fn sandboxed_frames_share_what_they_may_send() {
    let open = || {
        let tab = Site::Opaque(ImmutableOrigin::new_opaque());
        open_socket_in("http://sandboxed.example", tab)
    };
    let (first, _first_events, _first_server) = open();
    first.send(binary(100 * MB)).unwrap();
    let (second, events, _server) = open();
    second.send(binary(100 * MB)).unwrap();
    let event = events.recv_timeout(LONG).unwrap();
    assert!(matches!(event, WebSocketNetworkEvent::Fail), "{event:?}");
}

#[test]
fn a_socket_brings_only_the_cookies_of_its_server() {
    let host = |mut request: RequestBuilder, name: &str| {
        let mut url = request.url.url();
        url.as_mut_url().set_host(Some(name)).unwrap();
        request.url = UrlWithBlobClaim::from_url_without_having_claimed_blob(url);
        request
    };
    let (cookies, received) = channel();
    let cookies = Mutex::new(cookies);
    let (port, _requests) = serve_with(move |head, connection| {
        if head.contains(&"upgrade: websocket\r\n".to_owned()) {
            let cookie = head.iter().find(|line| line.starts_with("cookie: "));
            let _ = cookies.lock().unwrap().send(cookie.cloned());
        }
        if head[0].contains("redirect") {
            let to = head[0].split(['?', ' ']).nth(2).unwrap();
            let head = "HTTP/1.1 302 Found\r\nCache-Control: max-age=1000\r\nLocation: ";
            let rest = "Content-Length: 0\r\n\r\n";
            return connection.write_all(format!("{head}{to}\r\n{rest}").as_bytes());
        }
        let cookies = "Set-Cookie: key=secret; Path=/own\r\nSet-Cookie: odd=\u{e9}; Path=/\r\n";
        connection.write_all(&answer_with(cookies, ""))
    });
    let own = |path| host(get(port, path, "http://localhost"), "localhost");
    assert!(send(own("own")));

    // The network code has this redirect in its cache afterwards.
    let redirect = || get(port, &format!("redirect?http://localhost:{port}/own"), SITE);
    assert!(send(redirect()));
    let mut request = redirect().redirect_mode(RedirectMode::Follow);
    request.cache_mode = CacheMode::ForceCache;
    let cases = [
        (request, None),
        (own("own"), Some("cookie: key=secret\r\n")),
        // The library can't send the other one.
        (own(""), None),
    ];
    for (request, expected) in cases {
        // The server never opens a socket.
        let (_page, events) = ask_for_socket(request);
        let cookie = received.recv_timeout(LONG);
        let cookie = cookie.unwrap_or_else(|_| panic!("{expected:?} {:?}", events.try_recv()));
        assert_eq!(cookie.as_deref(), expected);
        drop(events);
    }
}

#[test]
fn a_server_gets_large_messages_whole() {
    let _alone = SPACE.lock();
    let (page, events, mut server) = open_socket("http://honest.example");
    std::thread::spawn(move || {
        // Together, this is more than can wait.
        for size in [0, 10, 64 * 1024, 100 * MB, 100 * MB] {
            page.send(binary(size)).unwrap();
            let event = events.recv_timeout(LONG).unwrap();
            let has_room = matches!(&event, WebSocketNetworkEvent::ReportCSPViolations(list) if list.is_empty());
            assert!(has_room, "{size}: {event:?}");
        }
        page.send(WebSocketDomAction::Close(Some(1000), None))
            .unwrap();
        let _ = events.recv_timeout(LONG);
    });
    let mut sizes = vec![0];
    loop {
        let (kind, data) = read_frame(&mut server).unwrap();
        if kind == CLOSE {
            break;
        }
        // Only the first part of a message says that it's binary.
        let is_first = sizes.last() == Some(&0);
        assert_eq!(kind & 15, if is_first { 2 } else { 0 });
        assert!(data.iter().all(|byte| *byte == b'a'));
        *sizes.last_mut().unwrap() += data.len();
        if kind & LAST != 0 {
            sizes.push(0);
        }
    }
    assert_eq!(sizes, [0, 10, 64 * 1024, 100 * MB, 100 * MB, 0]);
}

#[test]
fn a_server_can_answer_before_it_reads_on() {
    let _alone = SPACE.lock();
    let (page, events, mut server) = open_socket("http://echo.example");
    std::thread::spawn(move || {
        let mut message = vec![];
        loop {
            let (kind, data) = read_frame(&mut server)?;
            message.extend(data);
            if kind & LAST != 0 {
                let server = server.get_mut();
                write_patiently(server, &[LAST | 2, 127])?;
                write_patiently(server, &message.len().to_be_bytes())?;
                write_patiently(server, &message)?;
                message.clear();
            }
        }
        #[expect(unreachable_code)]
        io::Result::Ok(())
    });
    for _ in 0..4 {
        page.send(binary(15 * MB)).unwrap();
    }
    let mut echoed = 0;
    while echoed < 4 {
        match events.recv_timeout(LONG).unwrap() {
            WebSocketNetworkEvent::ReportCSPViolations(_) => {}
            WebSocketNetworkEvent::MessageReceived(_) => echoed += 1,
            event => panic!("{event:?}"),
        }
    }
}

#[test]
fn a_socket_does_not_wait_forever_for_the_answer_to_its_close() {
    let (page, events, mut server) = open_socket("http://unanswered.example");
    let close = |code| WebSocketDomAction::Close(Some(code), None);
    page.send(close(1000)).unwrap();
    let (kind, code) = read_frame(&mut server).unwrap();
    assert_eq!((kind, &code[..]), (CLOSE, &1000_u16.to_be_bytes()[..]));
    let event = events.recv_timeout(LONG).unwrap();
    assert!(matches!(event, WebSocketNetworkEvent::Fail), "{event:?}");
    assert_eq!(server.read(&mut [0]).unwrap_or(0), 0);

    // This server doesn't even read the close, and then the page goes away.
    let (page, events, mut server) = open_socket("http://unanswered.example");
    page.send(binary(100 * MB)).unwrap();
    page.send(close(1000)).unwrap();
    page.send(close(1001)).unwrap();
    let event = events.recv_timeout(LONG).unwrap();
    assert!(matches!(event, WebSocketNetworkEvent::Fail), "{event:?}");
    let read = io::copy(&mut server, &mut io::sink());
    assert!(read.is_err() || read.unwrap() < 100 * MB as u64);
}

#[test]
fn a_server_that_closes_a_socket_gets_an_answer() {
    let (_page, events, mut server) = open_socket("http://closes.example");
    server.get_mut().write_all(&[CLOSE, 2, 3, 0xe8]).unwrap();
    let event = events.recv_timeout(LONG).unwrap();
    assert!(
        matches!(event, WebSocketNetworkEvent::Close(Some(1000), _)),
        "{event:?}"
    );
    let (kind, code) = read_frame(&mut server).unwrap();
    assert_eq!((kind, &code[..]), (CLOSE, &1000_u16.to_be_bytes()[..]));
}

#[test]
fn a_cancelled_request_stops_its_upload() {
    for (source, announced) in BODY_KINDS {
        for server_reads in [true, false] {
            let server = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = if server_reads {
                serve_with(|_, connection| {
                    io::copy(connection, &mut io::sink())?;
                    Err(io::ErrorKind::ConnectionAborted.into())
                })
                .0
            } else {
                server.local_addr().unwrap().port()
            };
            let (body, asked, closed) = pieces(source.clone(), announced, 1000, usize::MAX);
            let request = request(port, "", SITE).body(Some(body));
            let id = request.id;
            let results = start(request);
            while asked.load(Ordering::Relaxed) < 10 {
                std::thread::sleep(Duration::from_millis(10));
            }
            cancel_async_fetch(vec![id], &NETWORK.lock().unwrap());
            assert!(!results.recv_timeout(LONG).unwrap().is_ok);
            let end = closed.recv_timeout(LONG);
            assert_eq!(end, Err(RecvTimeoutError::Disconnected));
        }
    }
}

#[test]
fn a_server_can_refuse_an_upload_before_its_end() {
    for (source, announced) in BODY_KINDS {
        let (port, _requests) = serve_with(|_, connection| {
            let head = "HTTP/1.1 413 Too Large\r\nConnection: close\r\nContent-Length: 0\r\n\r\n";
            connection.write_all(head.as_bytes())?;
            connection.shutdown(Shutdown::Write)?;
            std::thread::sleep(LONG);
            Err(io::ErrorKind::ConnectionAborted.into())
        });
        let (body, _, closed) = pieces(source, announced, 1000, usize::MAX);
        assert!(send(request(port, "", SITE).body(Some(body))));
        let end = closed.recv_timeout(LONG);
        assert_eq!(end, Err(RecvTimeoutError::Disconnected));
    }
}

/// A request that came over HTTP/2.
#[derive(Debug)]
struct SecureRequest {
    path: String,
    authority: String,
    has_password: bool,
    /// Its length, if all of it came.
    body: Option<usize>,
    handshake: Handshake,
}

#[derive(Clone, Copy, Debug)]
struct Handshake {
    /// Whether the connection goes on with the TLS session of an earlier one.
    is_resumed: bool,
    /// How both sides agreed on the key of the connection.
    key_exchange: NamedGroup,
    /// Whether the first message already had a key for X25519MLKEM768.
    is_post_quantum_ready: bool,
}

/// Speaks HTTP/2 over TLS. Leads from `/moved` to another address with a user name and a password,
/// wants a password for `/locked`, and takes none for `/signed-out`.
fn serve_securely() -> (u16, Receiver<SecureRequest>) {
    serve_securely_with(&[rustls::crypto::aws_lc_rs::DEFAULT_KX_GROUPS])
}

/// Each connection takes the next of these, and ends after a request until the last one stays.
fn serve_securely_with(
    key_exchanges: &[&[&'static dyn SupportedKxGroup]],
) -> (u16, Receiver<SecureRequest>) {
    // An Ed25519 key that is no secret.
    let mut key = b"\x30\x2e\x02\x01\x00\x30\x05\x06\x03\x2b\x65\x70\x04\x22\x04\x20".to_vec();
    key.extend([1; 32]);
    let certificate = CertificateDer::from_pem_slice(include_bytes!("tls.crt")).unwrap();
    let acceptor = |key_exchanges: &&[&'static dyn SupportedKxGroup]| {
        let mut provider = rustls::crypto::aws_lc_rs::default_provider();
        provider.kx_groups = key_exchanges.to_vec();
        let key = PrivatePkcs8KeyDer::from(key.clone()).into();
        let mut config = ServerConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![certificate.clone()], key)
            .unwrap();
        config.alpn_protocols = vec![b"h2".to_vec()];
        TlsAcceptor::from(Arc::new(config))
    };
    let mut acceptors: VecDeque<_> = key_exchanges.iter().map(acceptor).collect();

    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    server.set_nonblocking(true).unwrap();
    let port = server.local_addr().unwrap().port();
    let (sender, requests) = channel();
    std::thread::spawn(move || {
        let mut runtime = tokio::runtime::Builder::new_current_thread();
        runtime.enable_io().build().unwrap().block_on(async {
            let server = tokio::net::TcpListener::from_std(server).unwrap();
            loop {
                let (connection, _) = server.accept().await.unwrap();
                let acceptor = acceptors[0].clone();
                let is_last = acceptors.len() == 1;
                if !is_last {
                    acceptors.pop_front();
                }
                let sender = sender.clone();
                tokio::spawn(async move {
                    let is_post_quantum_ready = has_post_quantum_key(&connection).await;
                    let connection = acceptor.accept(connection).await.unwrap();
                    let tls = connection.get_ref().1;
                    let about = Handshake {
                        is_resumed: tls.handshake_kind() == Some(HandshakeKind::Resumed),
                        key_exchange: tls.negotiated_key_exchange_group().unwrap().name(),
                        is_post_quantum_ready,
                    };
                    let mut connection = h2::server::handshake(connection).await.unwrap();
                    while let Some(Ok((request, respond))) = connection.accept().await {
                        let sender = sender.clone();
                        tokio::spawn(answer_securely(request, respond, about, sender));
                        if !is_last {
                            connection.graceful_shutdown();
                        }
                    }
                });
            }
        });
    });
    (port, requests)
}

/// Looks into the first message of a TLS connection, and leaves it there.
async fn has_post_quantum_key(connection: &tokio::net::TcpStream) -> bool {
    let mut message = [0; 1 << 14];
    loop {
        let length = connection.peek(&mut message).await.unwrap();
        assert_ne!(length, 0);
        // The type, the version and the length come first.
        if length > 5 && length >= 5 + usize::from(u16::from_be_bytes([message[3], message[4]])) {
            // The number of the key exchange, and the length of its key.
            let start = [0x11, 0xec, 0x04, 0xc0];
            return message[..length].windows(4).any(|part| part == start);
        }
        tokio::task::yield_now().await;
    }
}

async fn answer_securely(
    request: http::Request<h2::RecvStream>,
    mut respond: h2::server::SendResponse<bytes::Bytes>,
    handshake: Handshake,
    requests: Sender<SecureRequest>,
) {
    let (head, mut stream) = request.into_parts();
    let mut body = Some(0);
    while let Some(data) = stream.data().await {
        let length = data.ok().map(|data| data.len());
        let _ = stream.flow_control().release_capacity(length.unwrap_or(0));
        body = body.zip(length).map(|(sum, length)| sum + length);
        if length.is_none() {
            break;
        }
    }
    let path = head.uri.path().to_owned();
    let authority = head.uri.authority().unwrap().to_string();
    let has_password = head.headers.contains_key(AUTHORIZATION);
    let host = authority.rsplit('@').next().unwrap();
    let answer = match path.as_str() {
        "/moved" => {
            let next = format!("https://b.example:y@{host}/next");
            Response::builder().status(307).header("Location", next)
        }
        "/locked" | "/signed-out" if !has_password || path == "/signed-out" => {
            let question = "Basic realm=\"a\"";
            Response::builder()
                .status(401)
                .header("WWW-Authenticate", question)
        }
        "/kept" => Response::builder().header("Cache-Control", "max-age=1000"),
        "/checked" => {
            let is_known = head.headers.contains_key(IF_NONE_MATCH);
            Response::builder()
                .status(if is_known { 304 } else { 200 })
                .header("Cache-Control", "no-cache")
                .header("ETag", "\"1\"")
        }
        _ => Response::builder(),
    };
    let _ = requests.send(SecureRequest {
        path,
        authority,
        has_password,
        body,
        handshake,
    });
    let _ = respond.send_response(answer.body(()).unwrap(), true);
}

fn secure_request(port: u16, start_of_address: &str, path: &str, site: &str) -> RequestBuilder {
    let address = format!("https://{start_of_address}127.0.0.1:{port}/{path}");
    let mut request = request(port, path, site).use_url_credentials(true);
    request.url =
        UrlWithBlobClaim::from_url_without_having_claimed_blob(ServoUrl::parse(&address).unwrap());
    request
}

#[test]
fn an_address_is_sent_without_its_user_name_and_password() {
    for has_body in [false, true] {
        let (port, requests) = serve_securely();
        for (path, expected) in [
            ("open", vec![("/open", false)]),
            ("moved", vec![("/moved", false), ("/next", false)]),
            ("locked", vec![("/locked", false), ("/locked", true)]),
        ] {
            let body = has_body.then(|| pieces(BodySource::Object, Some(3000), 1000, 3).0);
            let length = if has_body { 3000 } else { 0 };
            let request = secure_request(port, "a.example:x@", path, SITE).body(body);
            assert!(send(request), "{path}");
            for (path, has_password) in expected {
                let request = requests.recv_timeout(LONG).unwrap();
                assert_eq!(request.authority, format!("127.0.0.1:{port}"));
                assert_eq!(
                    (request.path.as_str(), request.has_password, request.body),
                    (path, has_password, Some(length))
                );
            }
        }
    }
}

#[test]
fn a_password_is_only_used_for_the_site_that_it_was_typed_on() {
    let (port, requests) = serve_securely();
    let picture = Destination::Image;
    for (login, path, destination, site, expected) in [
        // Anybody can have a picture shown in some pages.
        ("b:y@", "locked", picture, SITE, &[false][..]),
        ("a:x@", "locked", Destination::None, SITE, &[false, true]),
        // It's known now, and nothing has to be asked for.
        ("", "locked", Destination::None, SITE, &[true]),
        ("b:y@", "locked", picture, SITE, &[true]),
        (
            "",
            "locked",
            Destination::None,
            "http://b.example",
            &[false],
        ),
        ("", "signed-out", Destination::None, SITE, &[true]),
        ("", "locked", Destination::None, SITE, &[false]),
    ] {
        let request = secure_request(port, login, path, site).destination(destination);
        assert!(send(request));
        let has_password = requests.try_iter().map(|request| request.has_password);
        assert_eq!(
            has_password.collect::<Vec<_>>(),
            expected,
            "{login} {path} {site}"
        );
    }
}

#[test]
fn a_body_that_breaks_off_does_not_look_whole_over_http2() {
    let (port, requests) = serve_securely();
    let (short, ..) = pieces(BodySource::Object, Some(3001), 1000, 3);
    let broken = body(
        BodySource::Null,
        None,
        "part",
        Some(BodyChunkResponse::Error),
    );
    for body in [short, broken] {
        assert!(!send(secure_request(port, "", "", SITE).body(Some(body))));
        assert_eq!(requests.recv_timeout(LONG).unwrap().body, None);
    }
}

#[test]
fn sites_do_not_share_their_tls_sessions() {
    let (port, requests) = serve_securely();
    for site in [SITE, "http://b.example"] {
        assert!(send(secure_request(port, "", "", site)));
        let request = requests.recv_timeout(LONG).unwrap();
        assert!(!request.handshake.is_resumed, "{site}");
    }
}

/// These connections stay secret even if somebody records them now, and has a quantum computer later.
#[test]
fn connections_are_post_quantum_if_the_server_can() {
    // All of them have the same name, so the browser remembers what the one before chose.
    for (server, expected) in [
        (vec![X25519MLKEM768, X25519], NamedGroup::X25519MLKEM768),
        (vec![X25519], NamedGroup::X25519),
        (vec![X25519, X25519MLKEM768], NamedGroup::X25519MLKEM768),
        (vec![SECP384R1], NamedGroup::secp384r1),
        (
            vec![SECP384R1, SECP384R1MLKEM1024],
            NamedGroup::secp384r1MLKEM1024,
        ),
        (
            vec![SECP256R1, SECP256R1MLKEM768],
            NamedGroup::secp256r1MLKEM768,
        ),
    ] {
        let (port, requests) = serve_securely_with(&[&server]);
        assert!(send(secure_request(port, "", "", SITE)), "{expected:?}");
        let handshake = requests.recv_timeout(LONG).unwrap().handshake;
        assert_eq!(handshake.key_exchange, expected);
        assert!(handshake.is_post_quantum_ready, "{expected:?}");
    }
}

/// The address bar shows it, also for a page that comes from the web cache.
#[test]
fn the_web_cache_knows_how_an_answer_came() {
    let best = NamedGroup::X25519MLKEM768;
    let older = NamedGroup::X25519;
    // An answer that is asked about again is only as good as the weaker of the two connections.
    for (path, servers, expected) in [
        ("kept", [X25519MLKEM768, X25519], [best, best]),
        ("kept", [X25519, X25519MLKEM768], [older, older]),
        ("checked", [X25519MLKEM768, X25519MLKEM768], [best, best]),
        ("checked", [X25519MLKEM768, X25519], [best, older]),
        ("checked", [X25519, X25519MLKEM768], [older, older]),
    ] {
        let (port, requests) = serve_securely_with(&servers.each_ref().map(std::slice::from_ref));
        for expected in expected {
            let request = secure_request(port, "", path, SITE).method(Method::GET);
            let answer = start(request).recv_timeout(LONG).unwrap();
            assert_eq!(answer.key_exchange, Some(expected), "{path}, {servers:?}");
        }
        let asked: Vec<_> = requests
            .try_iter()
            .map(|request| request.handshake.key_exchange)
            .collect();
        let used = if path == "kept" { 1 } else { 2 };
        assert_eq!(asked, servers.map(|server| server.name())[..used], "{path}");
    }
}

#[test]
fn what_a_page_sends_when_it_closes_still_goes_out() {
    let (port, requests) = serve();
    let beacon = body(BodySource::Object, Some(4), "text", None);
    send(request(port, "", SITE).body(Some(beacon)));
    assert_eq!(requests.recv_timeout(LONG).unwrap().2, "text");
}

#[test]
fn a_page_does_not_choose_the_headers_with_the_length() {
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_LENGTH, HeaderValue::from_static("9"));
    headers.insert(TRANSFER_ENCODING, HeaderValue::from_static("chunked"));
    let (port, requests) = serve();
    for (method, body, expected) in [
        (Method::POST, None, ""),
        (Method::GET, None, ""),
        (Method::POST, Some(whole_body("text")), "text"),
    ] {
        let request = request(port, "", SITE).method(method).body(body);
        assert!(send(request.headers(headers.clone())));
        assert_eq!(requests.recv_timeout(LONG).unwrap().2, expected);
    }
}

#[test]
fn a_connection_is_not_used_again_after_a_body_that_broke_off() {
    let done = Some(BodyChunkResponse::Done);
    for (last, is_whole) in [
        (done, true),
        (Some(BodyChunkResponse::Error), false),
        (None, false),
    ] {
        let (port, requests) = serve();
        let stream = body(BodySource::Null, Some(9), "part", last);
        let sent = send(request(port, "stream", SITE).body(Some(stream)));
        assert_eq!(sent, is_whole);
        assert!(send(
            request(port, "next", SITE).body(Some(whole_body("text")))
        ));
        if is_whole {
            let (_, path, body) = requests.recv_timeout(LONG).unwrap();
            assert_eq!(
                (path.as_str(), body.as_str()),
                ("/stream", "4\r\npart\r\n0\r\n\r\n")
            );
        }
        let (_, path, body) = requests.recv_timeout(LONG).unwrap();
        assert_eq!((path.as_str(), body.as_str()), ("/next", "text"));
    }
}

#[test]
fn sites_and_requests_without_credentials_have_connections_of_their_own() {
    let (port, requests) = serve();
    let connection_of = |request: RequestBuilder| {
        assert!(send(request.body(Some(whole_body("text")))));
        // The connection is free again a moment after the answer.
        std::thread::sleep(Duration::from_millis(500));
        requests.recv_timeout(LONG).unwrap().0
    };
    let first = connection_of(request(port, "", SITE));
    assert_eq!(connection_of(request(port, "", SITE)), first);
    let other_site = connection_of(request(port, "", "http://b.example"));
    let without = request(port, "", SITE).credentials_mode(CredentialsMode::Omit);
    let without = connection_of(without);
    assert!(first != other_site && first != without && other_site != without);
    assert_eq!(connection_of(request(port, "", SITE)), first);
}

const MB: usize = 1024 * 1024;

/// How often each of these requests reaches the server, when the next one starts after the last
/// one has ended.
fn count(requests: &Receiver<Received>, sent: Vec<RequestBuilder>) -> Vec<usize> {
    let count = |request| {
        assert!(send(request));
        // The server says so a moment after its answer.
        std::thread::sleep(Duration::from_millis(100));
        requests.try_iter().count()
    };
    sent.into_iter().map(count).collect()
}

#[test]
fn shared_domains_have_no_cookies_in_any_spelling() {
    let url = ServoUrl::parse("https://someone.github.io").unwrap();
    for source in [CookieSource::HTTP, CookieSource::NonHTTP] {
        for (domain, is_kept) in [
            ("github.io", false),
            ("GitHub.IO", false),
            (".GITHUB.io", false),
            ("Someone.GitHub.io", true),
        ] {
            let text = format!("a=1; Domain={domain}");
            let cookie = ServoCookie::from_cookie_string(&text, &url, source);
            assert_eq!(cookie.is_some(), is_kept, "{domain}");
        }
    }
}

/// Four cookies, with every way to say which requests they go along with.
fn each_kind(prefix: &str) -> String {
    [
        "none=1; SameSite=None; Secure",
        "lax=1; SameSite=Lax",
        "strict=1; SameSite=Strict",
        "plain=1",
    ]
    .map(|cookie| format!("Set-Cookie: {prefix}-{cookie}\r\n"))
    .concat()
}

#[test]
fn cookies_go_along_as_the_website_wants() {
    let (sender, received) = channel();
    let sender = Mutex::new(sender);
    let (port, _requests) = serve_with(move |head, connection| {
        let find = |name| {
            head.iter()
                .find_map(|line| Some(line.strip_prefix(name)?.trim()))
        };
        let mut cookies: Vec<_> = find("cookie: ").unwrap_or_default().split("; ").collect();
        cookies.retain(|cookie| cookie.starts_with("own-") || cookie.starts_with("set-"));
        cookies.sort_unstable();
        let site = find("sec-fetch-site: ").unwrap_or_default();
        let _ = (sender.lock().unwrap()).send(format!("{} {site}", cookies.join(" ")));
        let prefix = if head[0].contains("sign-in") {
            "own"
        } else {
            "set"
        };
        let headers = if head[0].contains("asks") {
            String::new()
        } else {
            each_kind(prefix)
        };
        connection.write_all(&answer_with(&headers, ""))
    });
    let own = &format!("http://127.0.0.1:{port}");
    let in_tab_of = |mut request: RequestBuilder, scheme: &str, host: Host| {
        let scheme = scheme.to_owned();
        let client = request.client.as_mut().unwrap();
        client.network_partition_key = Some(Site::Tuple { scheme, host });
        request
    };
    let own_host = || Host::Ipv4([127, 0, 0, 1].into());
    let part = |from: &str| in_tab_of(get(port, "cookies/asks", from), "", own_host());
    let navigate = |request: RequestBuilder, destination| {
        let request = request.mode(RequestMode::Navigate);
        request
            .redirect_mode(RedirectMode::Manual)
            .destination(destination)
    };
    let page = |from| navigate(get(port, "cookies/asks", from), Destination::Document);
    let form = |from| page(from).method(Method::POST);
    let frame = |from| navigate(part(from), Destination::IFrame);
    let by_person = || page(SITE).origin(PERSON.clone());
    let sees = |request| {
        assert!(send(request));
        received.recv_timeout(LONG).unwrap()
    };

    sees(get(port, "cookies/sign-in", own));
    let all = "own-lax=1 own-none=1 own-plain=1 own-strict=1";
    let public = "own-none=1";
    let other_tab = Host::parse("a.example").unwrap();
    for (what, request, cookies, site) in [
        ("part", part(own), all, "same-origin"),
        ("frame", frame(own), all, "same-origin"),
        ("part of another page", part(SITE), public, "cross-site"),
        ("frame from another page", frame(SITE), public, "cross-site"),
        (
            "part in another tab",
            in_tab_of(part(own), "", other_tab.clone()),
            public,
            "same-origin",
        ),
        (
            "frame in another tab",
            in_tab_of(frame(own), "", other_tab),
            public,
            "same-origin",
        ),
        (
            "around it",
            in_tab_of(part(own), APART, own_host()),
            public,
            "same-origin",
        ),
        ("page", page(own), all, "same-origin"),
        ("form", form(own), all, "same-origin"),
        ("typed", by_person(), all, "none"),
        (
            "link",
            page(SITE),
            "own-lax=1 own-none=1 own-plain=1",
            "cross-site",
        ),
        // The plain one is new.
        (
            "form elsewhere",
            form(SITE),
            "own-none=1 own-plain=1",
            "cross-site",
        ),
    ] {
        assert_eq!(sees(request), format!("{cookies} {site}"), "{what}");
    }

    // Parts of other websites only set cookies that are for everyone.
    let set = |request: RequestBuilder| {
        let mut address = request.url.url();
        address.as_mut_url().set_path("cookies/sets");
        let mut request = request;
        request.url = UrlWithBlobClaim::from_url_without_having_claimed_blob(address);
        sees(request);
        sees(part(own))
    };
    assert_eq!(set(part(SITE)), format!("{all} set-none=1 same-origin"));
    let both = format!("{all} set-lax=1 set-none=1 set-plain=1 set-strict=1 same-origin");
    assert_eq!(set(page(SITE)), both);
}

#[test]
fn forms_of_other_websites_only_bring_new_cookies() {
    let address = ServoUrl::parse("https://a.example/").unwrap();
    let mut jar = CookieStorage::new(100);
    let mut sees = |text: &str, age| {
        let mut cookie =
            ServoCookie::from_cookie_string(text, &address, CookieSource::HTTP).unwrap();
        cookie.creation_time -= Duration::from_secs(age);
        jar.push(cookie, &address, CookieSource::HTTP);
        jar.cookies_for_url(&address, CookieSource::HTTP, Asker::Form)
    };
    assert_eq!(sees("a=1", 100).as_deref(), Some("a=1"));
    // The same again isn't new.
    assert_eq!(sees("b=1", 130).as_deref(), Some("a=1"));
    assert_eq!(sees("b=1", 0).as_deref(), Some("a=1"));
    assert_eq!(sees("b=2", 0).as_deref(), Some("a=1; b=2"));
    assert_eq!(sees("b=2; SameSite=Lax", 0).as_deref(), Some("a=1"));
}

#[test]
fn cookies_for_all_websites_need_encryption() {
    let store = |text: &str, address: &str| {
        let url = ServoUrl::parse(address).unwrap();
        ServoCookie::from_cookie_string(text, &url, CookieSource::HTTP).is_some()
    };
    for (text, address, is_kept) in [
        ("a=1; SameSite=None", "https://a.example/", false),
        ("a=1; SameSite=None; Secure", "https://a.example/", true),
        ("a=1; SameSite=None; Secure", "http://a.example/", false),
        ("a=1; SameSite=None; Secure", "http://localhost/", true),
        ("a=1; SameSite=Lax", "http://a.example/", true),
    ] {
        assert_eq!(store(text, address), is_kept, "{text} {address}");
    }
}

#[test]
fn cookies_have_a_limited_size() {
    let long = "a".repeat(5000);
    let store = |text: &str, path: &str| {
        let url = ServoUrl::parse(&format!("https://a.example/{path}")).unwrap();
        ServoCookie::from_cookie_string(text, &url, CookieSource::HTTP)
    };
    assert!(store(&format!("n={}", &long[..4095]), "").is_some());
    assert!(store(&format!("n={}", &long[..4096]), "").is_none());
    assert!(store("n=v", &format!("{long}/")).is_none());

    let text = format!("n=v; Path=/{long}; Other={long}; Secure; SameSite=Lax; Max-Age=9");
    let cookie = store(&text, "folder/page").unwrap().cookie;
    assert_eq!(cookie.path(), Some("/folder"));
    assert_eq!(cookie.secure(), Some(true));
    assert_eq!(cookie.same_site().unwrap().to_string(), "Lax");
    assert!(cookie.max_age().is_some() && cookie.expires_datetime().is_some());
    // The text that it was read from is gone.
    assert_eq!(cookie.name_raw(), None);
}

#[test]
fn a_server_can_ask_for_https_for_any_time() {
    let longest = Duration::from_secs(u64::MAX);
    let host = "a.example".to_owned();
    let entry = HstsEntry::new(host, IncludeSubdomains::Included, Some(longest));
    assert!(!entry.unwrap().is_expired());
}

#[test]
fn a_server_can_allow_requests_for_any_time() {
    let (port, requests) = serve_with(|_, connection| {
        let headers = format!(
            "Access-Control-Allow-Origin: *\r\nAccess-Control-Allow-Methods: PUT\r\n\
             Access-Control-Max-Age: {}\r\n",
            u64::MAX
        );
        connection.write_all(&answer_with(&headers, ""))
    });
    let put = |site| {
        request(port, "", site)
            .method(Method::PUT)
            .mode(RequestMode::CorsMode)
            .use_cors_preflight(true)
            .credentials_mode(CredentialsMode::Omit)
    };
    // With a question before it only the first time, for each site.
    let sent = vec![put(SITE), put(SITE), put("http://b.example")];
    assert_eq!(count(&requests, sent), [2, 1, 2]);
}

#[test]
fn long_lists_in_headers_are_read_quickly() {
    let names = |start: &str, end: &str| -> String {
        (0..50_000).map(|n| format!("{start}{n:x}{end}")).collect()
    };
    let allowed = names("", ",");
    let anyone = "Access-Control-Allow-Origin: *\r\n";
    let mut slow = vec![];
    for headers in [
        format!("{anyone}Access-Control-Allow-Headers: {allowed}\r\n"),
        format!("{anyone}Access-Control-Allow-Methods: {allowed}\r\n"),
        format!("{anyone}Content-Type: text/plain{}\r\n", names(";", "=1")),
    ] {
        let start_of_headers = headers[..70].to_owned();
        let (port, _requests) =
            serve_with(move |_, connection| connection.write_all(&answer_with(&headers, "")));
        let request = request(port, "", SITE)
            .mode(RequestMode::CorsMode)
            .use_cors_preflight(true)
            .credentials_mode(CredentialsMode::Omit);
        let start_time = Instant::now();
        let answer = start(request).recv_timeout(LONG).unwrap();
        assert!(answer.is_ok);
        if start_time.elapsed() > QUICK {
            slow.push(start_of_headers);
        }
        if let Some(kind) = answer.headers.get(CONTENT_TYPE) {
            assert_eq!(kind, "text/plain");
        }
    }
    assert!(slow.is_empty(), "{slow:?}");
}

#[test]
fn a_data_address_has_a_short_type() {
    let parameters: String = (0..50_000).map(|n| format!(";{n:x}=1")).collect();
    for (parameters, is_ok) in [(";a=1", true), (&parameters, false)] {
        let address = format!("data:text/plain{parameters},text");
        let mut request = get(0, "", SITE);
        request.url = UrlWithBlobClaim::from_url_without_having_claimed_blob(
            ServoUrl::parse(&address).unwrap(),
        );
        let start_time = Instant::now();
        assert_eq!(send(request), is_ok);
        assert!(start_time.elapsed() < QUICK);
    }
}

#[test]
fn a_content_type_can_have_any_letters() {
    let (port, _requests) = serve_with(|_, connection| {
        let headers = "Content-Type: text/plain; charset=\u{e9}\r\n";
        connection.write_all(&answer_with(headers, "text"))
    });
    let answer = start(get(port, "", SITE)).recv_timeout(LONG).unwrap();
    assert!(answer.is_ok);
    assert_eq!(answer.length, 4);
}

#[test]
fn nobody_is_sent_on_to_a_name_that_is_too_long() {
    let (port, _requests) = serve_with(|_, connection| {
        let name = "a.".repeat(190_000);
        let head = format!("HTTP/1.1 302 Found\r\nLocation: http://{name}example/\r\n");
        connection.write_all(format!("{head}Content-Length: 0\r\n\r\n").as_bytes())
    });
    let start_time = Instant::now();
    assert!(!send(get(port, "", SITE)));
    assert!(start_time.elapsed() < QUICK);
}

#[test]
fn a_website_cannot_ask_for_the_password_of_the_proxy() {
    let (port, _requests) = serve_with(|_, connection| {
        let head = "HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic\r\n";
        connection.write_all(format!("{head}Content-Length: 0\r\n\r\n").as_bytes())
    });
    let mut request = get(port, "", SITE);
    request.target_webview_id = Some(TEST_WEBVIEW_ID);
    assert!(!send(request));
}

#[test]
fn a_stored_answer_keeps_the_headers_of_its_body() {
    let (port, _requests) = serve_with(|head, connection| {
        if !head.iter().any(|line| line.starts_with("if-none-match:")) {
            let headers = "Content-Type: text/plain\r\nX-Content-Type-Options: nosniff\r\n\
                           Cache-Control: no-cache\r\nETag: \"1\"\r\nX-Other: old\r\n";
            return connection.write_all(&answer_with(headers, "text"));
        }
        connection.write_all(
            b"HTTP/1.1 304 Not Modified\r\nContent-Type: text/html\r\n\
              X-Content-Type-Options: none\r\nETag: \"1\"\r\nX-Other: new\r\n\r\n",
        )
    });
    for other in ["old", "new", "new"] {
        let answer = start(get(port, "", SITE)).recv_timeout(LONG).unwrap();
        assert!(answer.is_ok);
        assert_eq!(answer.length, 4);
        assert_eq!(answer.headers["content-type"], "text/plain");
        assert_eq!(answer.headers["x-content-type-options"], "nosniff");
        assert_eq!(answer.headers["x-other"], other);
    }
}

#[test]
fn a_stored_answer_does_not_get_a_type_later() {
    let (port, _requests) = serve_with(|head, connection| {
        if !head.iter().any(|line| line.starts_with("if-none-match:")) {
            let headers = "Cache-Control: no-cache\r\nETag: \"1\"\r\n";
            return connection.write_all(&answer_with(headers, "text"));
        }
        connection.write_all(b"HTTP/1.1 304 Not Modified\r\nContent-Type: text/html\r\n\r\n")
    });
    for _ in 0..3 {
        let answer = start(get(port, "", SITE)).recv_timeout(LONG).unwrap();
        assert_eq!(answer.length, 4);
        assert!(!answer.headers.contains_key(CONTENT_TYPE));
    }
}

#[test]
fn answers_that_differ_by_unusual_headers_are_not_used_again() {
    let (port, requests) = serve_with(|head, connection| {
        let names = match &head[0] {
            path if path.contains("long") => "a,".repeat(100_000),
            path if path.contains("unreadable") => "\u{e9},".to_owned(),
            _ => "a,".repeat(100),
        };
        let headers = format!("Cache-Control: max-age=1000\r\nVary: {names}x-k\r\n");
        connection.write_all(&answer_with(&headers, "text"))
    });
    let ask = |path: &str, number: usize| {
        let mut request = get(port, path, "http://vary.example");
        request.headers.insert("x-k", number.into());
        request
    };
    let sent = vec![ask("long", 0), ask("long", 0), ask("", 0), ask("", 0)];
    assert_eq!(count(&requests, sent), [1, 1, 1, 0]);
    let sent = vec![ask("unreadable", 0), ask("unreadable", 0)];
    assert_eq!(count(&requests, sent), [1, 1]);
    // Only the newest answers for the same address are kept.
    count(&requests, (1..=50).map(|number| ask("", number)).collect());
    let sent = vec![ask("", 50), ask("", 1), ask("", 0)];
    assert_eq!(count(&requests, sent), [0, 0, 1]);
}

#[test]
fn a_page_load_has_a_stored_answer_of_its_own() {
    let (port, requests) = serve_with(|_, connection| {
        connection.write_all(&answer_with("Cache-Control: max-age=1000\r\n", "text"))
    });
    let own = format!("http://127.0.0.1:{port}");
    let part = |path: &str| get(port, path, &own);
    let load = |path: &str, kind| part(path).mode(RequestMode::Navigate).destination(kind);
    let other = ServoUrl::parse(SITE).unwrap().origin();
    for kind in [Destination::Document, Destination::IFrame] {
        let path = format!("{kind:?}");
        let from_other = || load(&path, kind).origin(other.clone());
        let sent = vec![part(&path), load(&path, kind), from_other()];
        assert_eq!(count(&requests, sent), [1, 1, 1]);
        let sent = vec![part(&path), load(&path, kind), from_other()];
        assert_eq!(count(&requests, sent), [0, 0, 0]);
    }
    let sent = vec![load("", Destination::Document), part("")];
    assert_eq!(count(&requests, sent), [1, 1]);
}

/// The tests that need much of the space for what is on its way take turns.
static SPACE: Mutex<()> = Mutex::new(());

/// Also when macOS has no space for a while, because many servers send much at once. It takes a
/// piece of this size as a whole or not at all, but can take a part of a larger one and still say
/// that it has none.
fn write_patiently(connection: &mut TcpStream, bytes: &[u8]) -> io::Result<()> {
    const PIECE: usize = 2048;
    const NO_SPACE: i32 = 55;
    let mut has_waited = false;
    for piece in bytes.chunks(PIECE) {
        while let Err(error) = connection.write_all(piece) {
            if !cfg!(target_os = "macos") || error.raw_os_error() != Some(NO_SPACE) {
                return Err(error);
            }
            if !std::mem::replace(&mut has_waited, true) {
                eprintln!("No space for a while");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    Ok(())
}

/// Sends a body of this length, whose last byte comes after `wait`.
fn send_large(connection: &mut TcpStream, length: usize, wait: impl Fn()) -> io::Result<()> {
    let head = "HTTP/1.1 200 OK\r\nCache-Control: max-age=1000\r\nAccess-Control-Allow-Origin: *";
    let head = format!("{head}\r\nContent-Length: {length}\r\n\r\n");
    write_patiently(connection, head.as_bytes())?;
    write_patiently(connection, &vec![b'a'; length - 1])?;
    wait();
    write_patiently(connection, b"a")
}

/// Servers that wait in the middle of their answers until this is dropped, also if the test fails.
struct Waiting {
    arrived: Receiver<()>,
    _until: Sender<()>,
}

impl Waiting {
    fn wait_for(&self, count: usize) {
        for _ in 0..count {
            self.arrived.recv_timeout(LONG).unwrap();
        }
        // The last parts can still be on their way through the system.
        std::thread::sleep(Duration::from_secs(1));
    }
}

/// Returns what each of these servers calls to wait.
fn waiting() -> (impl Fn() + Send + Sync, Waiting) {
    let (arrives, arrived) = channel();
    let (_until, end) = channel();
    let end = Mutex::new(end);
    let wait = move || {
        let _ = arrives.send(());
        let _: Result<(), _> = end.lock().unwrap().recv();
    };
    (wait, Waiting { arrived, _until })
}

#[test]
fn a_very_large_answer_arrives_whole_but_is_not_stored() {
    let _alone = SPACE.lock();
    let (port, requests) = serve_with(|head, connection| {
        if head[0].contains("known") {
            return send_large(connection, 60 * MB, || {});
        }
        // Its length only shows at the end.
        let head = "HTTP/1.1 200 OK\r\nCache-Control: max-age=1000\r\nConnection: close\r\n\r\n";
        connection.write_all(head.as_bytes())?;
        write_patiently(connection, &vec![b'a'; 60 * MB])?;
        Err(io::ErrorKind::ConnectionAborted.into())
    });
    for path in ["known", "open"] {
        // The second one starts while the first one is still arriving.
        let request = || get(port, path, "http://large.example");
        let answers = [start(request()), start(request())];
        for answer in answers {
            let answer = answer.recv_timeout(LONG).unwrap();
            assert!(answer.is_ok);
            assert_eq!(answer.length, 60 * MB);
        }
    }
    assert_eq!(
        count(&requests, vec![get(port, "known", "http://large.example")]),
        [3]
    );
}

#[test]
fn a_site_only_has_its_share_of_the_web_cache() {
    let (port, requests) = serve_with(|head, connection| {
        let is_small = head[0].contains("small");
        send_large(connection, if is_small { 10 } else { 10 * MB }, || {})
    });
    let large = |number| get(port, &format!("{number}"), "http://full.example");
    let small = || get(port, "small", "http://other.example");
    assert_eq!(count(&requests, vec![small()]), [1]);
    assert_eq!(count(&requests, (0..8).map(large).collect()), [1; 8]);
    let sent = vec![small(), large(7), large(0)];
    assert_eq!(count(&requests, sent), [0, 0, 1]);
}

/// The right hash for an answer of 40 MB from [`send_large`].
const HASH: &str = "sha256-of3k0gHJGogHAPIq2z3lzxfT5z2wwAL9fLxyGxdXH2Y=";
/// The one for 10 bytes.
const HASH_OF_SMALL: &str = "sha256-vyy1imj2hNlaO3jvj2Ycmk5bCegsyPnMiMzpBSjK6yc=";

#[test]
fn a_site_cannot_keep_very_much_that_is_still_arriving() {
    let _alone = SPACE.lock();
    let (wait, servers) = waiting();
    let asked = Arc::new(AtomicUsize::new(0));
    let number = asked.clone();
    let (port, requests) = serve_with(move |_, connection| {
        let is_early = number.fetch_add(1, Ordering::Relaxed) < 4;
        send_large(connection, 40 * MB, || {
            if is_early {
                wait();
            }
        })
    });
    let start_all =
        || ["1", "2", "3", "4"].map(|path| start(get(port, path, "http://many.example")));
    let first = start_all();
    servers.wait_for(4);
    let second = start_all();
    std::thread::sleep(Duration::from_secs(1));
    // The others wait for what is kept.
    assert_eq!(asked.load(Ordering::Relaxed), 5);
    drop(servers);
    for answer in first.into_iter().chain(second) {
        assert!(answer.recv_timeout(LONG).unwrap().is_ok);
    }
    // There's room again.
    std::thread::sleep(Duration::from_millis(100));
    let _ = requests.try_iter().count();
    let alone = || get(port, "alone", "http://many.example");
    assert_eq!(count(&requests, vec![alone(), alone()]), [1, 0]);
}

#[test]
fn a_file_with_a_hash_has_room_whatever_else_arrives() {
    let _alone = SPACE.lock();
    let (wait, servers) = waiting();
    let (port, _requests) = serve_with(move |head, connection| {
        let is_waiting = head[0].contains("waits");
        send_large(connection, 40 * MB, || {
            if is_waiting {
                wait();
            }
        })
    });
    let file = |path: &str, site, hash: &str| {
        let mut request = get(port, path, site)
            .mode(RequestMode::CorsMode)
            .credentials_mode(CredentialsMode::Omit)
            .integrity_metadata(hash.to_owned());
        let tab = ServoUrl::parse("http://hashed.example").unwrap().origin();
        let client = request.client.as_mut().unwrap();
        client.network_partition_key = Some(Site::from_origin(&tab));
        request
    };
    let own = "http://hashed.example";
    // Some are only kept for the cache, and a frame of another site holds others.
    let others = ["1", "2", "3"].map(|number| {
        let path = format!("waits-{number}");
        let kept = start(file(&path, own, ""));
        let held = start(file(&format!("{path}-held"), "http://frame.example", HASH));
        [kept, held]
    });
    servers.wait_for(6);
    assert!(send(file("last", own, HASH)));
    // The frame has no room for more.
    assert!(!send(file("last-of-frame", "http://frame.example", HASH)));
    drop(servers);
    for answer in others.into_iter().flatten() {
        assert!(answer.recv_timeout(LONG).unwrap().is_ok);
    }
}

#[test]
fn all_sites_together_cannot_keep_too_much_that_is_still_arriving() {
    let _alone = SPACE.lock();
    // 8 sites with 126 MB each, so 16 MB are left for the next one.
    let (wait, servers) = waiting();
    let asked = Arc::new(AtomicUsize::new(0));
    let number = asked.clone();
    let (port, _requests) = serve_with(move |head, connection| {
        if head[0].contains("last") {
            number.fetch_add(1, Ordering::Relaxed);
            let is_small = head[0].contains("small");
            return send_large(connection, if is_small { 10 } else { 40 * MB }, || {});
        }
        send_large(connection, 42 * MB, &wait)
    });
    let answers: Vec<_> = (0..24)
        .map(|n| {
            start(get(
                port,
                &format!("{n}"),
                &format!("http://part{}.example", n / 3),
            ))
        })
        .collect();
    let last = |path: &str, hash: &str| {
        send(
            get(port, path, "http://last.example")
                .mode(RequestMode::CorsMode)
                .credentials_mode(CredentialsMode::Omit)
                .integrity_metadata(hash.to_owned()),
        )
    };
    servers.wait_for(24);
    // Nobody gets what can't be kept until its hash is known. There's always room for a little.
    let is_right = [
        last("last", HASH),
        last("last-small", HASH_OF_SMALL),
        last("last-small", HASH),
    ];
    let while_full = asked.swap(0, Ordering::Relaxed);
    // The rest of the first one may still arrive. It has to end before there's room for it.
    std::thread::sleep(Duration::from_secs(1));
    drop(servers);
    for answer in answers {
        assert!(answer.recv_timeout(LONG).unwrap().is_ok);
    }
    assert_eq!((is_right, while_full), ([false, true, false], 2));
    // There's room again.
    std::thread::sleep(Duration::from_millis(100));
    assert!(last("last", HASH) && last("last", HASH));
    assert_eq!(asked.load(Ordering::Relaxed), 1);
}

#[test]
fn a_part_of_a_file_never_comes_from_the_cache() {
    let (port, requests) = serve_with(|head, connection| {
        let Some(range) = head
            .iter()
            .find_map(|line| line.strip_prefix("range: bytes="))
        else {
            return connection.write_all(&answer_with("Cache-Control: max-age=1000\r\n", "text"));
        };
        let (status, body) = match range.trim() {
            "-2" => ("206 Partial Content\r\nContent-Range: bytes 2-3/4", "xt"),
            "1-" => ("206 Partial Content\r\nContent-Range: bytes 1-3/4", "ext"),
            _ => ("416 Range Not Satisfiable\r\nContent-Range: bytes */4", ""),
        };
        let length = body.len();
        let headers = format!("Cache-Control: max-age=1000\r\nContent-Length: {length}");
        write!(connection, "HTTP/1.1 {status}\r\n{headers}\r\n\r\n{body}")
    });
    let file = || get(port, "", "http://range.example");
    // Before the whole file is stored, and after that.
    for sent in [1, 0] {
        for (range, length) in [("bytes=9-", 0), ("bytes=-2", 2), ("bytes=1-", 3)] {
            let mut part = file();
            part.headers.insert(RANGE, HeaderValue::from_static(range));
            let answer = start(part).recv_timeout(LONG).unwrap();
            assert_eq!((answer.is_ok, answer.length), (true, length), "{range}");
            requests.recv_timeout(LONG).unwrap();
        }
        let answer = start(file()).recv_timeout(LONG).unwrap();
        assert_eq!((answer.is_ok, answer.length), (true, 4));
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(requests.try_iter().count(), sent);
    }
}

/// Servers trust it to be the page that a request comes from.
#[test]
fn an_origin_is_sent_whole_or_not_at_all() {
    for own in [
        "https://a.example",
        "http://a.example:8000",
        "http://[::1]:8000",
    ] {
        let origin = ServoUrl::parse(own).unwrap().origin();
        assert_eq!(serialize_origin(&origin).to_string(), own);
    }
    for host in [
        "b.example#.a.example",
        "b.example/.a.example",
        "b.example?.a.example",
    ] {
        let host = Host::Domain(host.to_owned());
        let origin = ImmutableOrigin::Tuple("https".to_owned(), host, 443);
        assert_eq!(serialize_origin(&origin).to_string(), "null");
    }
}

#[test]
fn an_answer_that_is_still_good_can_still_be_arriving() {
    let asked_again = Barrier::new(2);
    let (port, _requests) = serve_with(move |head, connection| {
        if head.iter().any(|line| line.starts_with("if-none-match:")) {
            connection.write_all(b"HTTP/1.1 304 Not Modified\r\nETag: \"1\"\r\n\r\n")?;
            asked_again.wait();
            return Ok(());
        }
        let headers = "Cache-Control: no-cache\r\nETag: \"1\"\r\nContent-Length: 8";
        write!(connection, "HTTP/1.1 200 OK\r\n{headers}\r\n\r\ntext")?;
        asked_again.wait();
        // Long enough for the other answer to arrive first.
        std::thread::sleep(Duration::from_secs(1));
        connection.write_all(b"text")
    });
    let file = || start(get(port, "", "http://good.example"));
    let first = file();
    // The answer has to be in the cache by then.
    std::thread::sleep(Duration::from_secs(1));
    for answer in [file(), first] {
        let answer = answer.recv_timeout(LONG).unwrap();
        assert_eq!((answer.is_ok, answer.length), (true, 8));
    }
}

/// A page asks for a script early, and once more when it comes to it. A server that never answers
/// one page doesn't keep another one of the same site waiting.
#[test]
fn a_page_waits_for_its_own_early_scripts_only() {
    for (path, kept) in [("kept", "max-age=60"), ("asked-again", "no-cache")] {
        let (arrived, arrivals) = channel();
        let (may_answer, go_on) = channel::<()>();
        let go_on = Mutex::new(Some(go_on));
        let (port, _requests) = serve_with(move |_, connection| {
            arrived.send(()).unwrap();
            let is_first = go_on.lock().unwrap().take();
            if let Some(go_on) = is_first {
                let _ = go_on.recv();
            }
            let headers = format!("Cache-Control: {kept}\r\n");
            connection.write_all(&answer_with(&headers, "text"))
        });
        let script = |page| {
            let request = get(port, path, "http://script.example").pipeline_id(page);
            start(request.destination(Destination::Script))
        };
        let early = script(Some(TEST_PIPELINE_ID));
        arrivals.recv_timeout(LONG).unwrap();
        let again = script(Some(TEST_PIPELINE_ID));
        std::thread::sleep(Duration::from_millis(100));
        let of_other_page = script(None);
        let other = of_other_page.recv_timeout(LONG).unwrap();
        assert_eq!((other.is_ok, other.length), (true, 4));
        may_answer.send(()).unwrap();
        for answer in [early, again] {
            let answer = answer.recv_timeout(LONG).unwrap();
            assert_eq!((answer.is_ok, answer.length), (true, 4));
        }
        assert_eq!(arrivals.try_iter().count(), 1, "{path}");
    }
}

/// A stored copy that has to be checked first still is, after a page waited for its early script.
#[test]
fn an_older_copy_is_not_what_a_page_waited_for() {
    let (arrived, arrivals) = channel();
    let (may_answer, go_on) = channel::<()>();
    let go_on = Mutex::new(go_on);
    let number = AtomicUsize::new(0);
    let (port, _requests) = serve_with(move |head, connection| {
        let is_check = head.iter().any(|line| line.starts_with("if-none-match:"));
        arrived.send(is_check).unwrap();
        match number.fetch_add(1, Ordering::Relaxed) {
            0 => {
                let headers = "Cache-Control: no-cache\r\nETag: \"1\"\r\n";
                connection.write_all(&answer_with(headers, "old"))
            }
            1 => {
                let _ = go_on.lock().unwrap().recv();
                connection.write_all(b"HTTP/1.1 503 Busy\r\nContent-Length: 0\r\n\r\n")
            }
            _ => connection.write_all(&answer_with("Cache-Control: no-store\r\n", "newer")),
        }
    });
    let script = || {
        let request = get(port, "", "http://older.example").pipeline_id(Some(TEST_PIPELINE_ID));
        start(request.destination(Destination::Script))
    };
    assert_eq!(script().recv_timeout(LONG).unwrap().length, 3);
    let early = script();
    let checks = [(); 2].map(|()| arrivals.recv_timeout(LONG).unwrap());
    let again = script();
    std::thread::sleep(Duration::from_millis(300));
    may_answer.send(()).unwrap();
    assert_eq!(early.recv_timeout(LONG).unwrap().length, 0);
    assert_eq!(again.recv_timeout(LONG).unwrap().length, 5);
    assert_eq!((checks, arrivals.try_recv()), ([false, true], Ok(true)));
}

/// Each of the wrong ones starts with the right text.
#[test]
fn a_body_with_a_hash_comes_after_its_head_or_not_at_all() {
    let (port, _requests) = serve_with(|head, connection| {
        let headers = "HTTP/1.1 200 OK\r\nConnection: close\r\nAccess-Control-Allow-Origin: *\r\n";
        if head[0].contains("damaged") {
            write!(connection, "{headers}Content-Encoding: gzip\r\n\r\n")?;
            connection.write_all(b"\x1f\x8b\x08\0\0\0\0\0\0\xff")?;
            // A part that isn't compressed, and one of a kind that doesn't exist.
            connection.write_all(b"\0\x04\0\xfb\xfftext\xff")?;
        } else if head[0].contains("broken-off") {
            write!(connection, "{headers}Content-Length: 9\r\n\r\ntext")?;
        } else if head[0].contains("longer") {
            write!(connection, "{headers}Content-Length: 5\r\n\r\ntexts")?;
        } else {
            write!(connection, "{headers}Content-Length: 4\r\n\r\ntext")?;
        }
        Err(io::ErrorKind::ConnectionAborted.into())
    });
    for (path, expected) in [
        ("right", (true, 4)),
        ("longer", (false, 0)),
        ("broken-off", (false, 0)),
        ("damaged", (false, 0)),
    ] {
        let hash = "sha256-mC2ePrmW9VnmM/TRlN7zdh2Qn1o7ZH0ahR/q1nwyydE=".to_owned();
        let request = get(port, path, SITE)
            .mode(RequestMode::CorsMode)
            .credentials_mode(CredentialsMode::Omit)
            .integrity_metadata(hash);
        let answer = start(request).recv_timeout(LONG).unwrap();
        assert_eq!((answer.is_ok, answer.length), expected, "{path}");
    }
}

#[test]
fn nobody_waits_for_an_answer_that_is_not_kept() {
    let _alone = SPACE.lock();
    let (first_may_go_on, go_on) = channel();
    let go_on = Mutex::new(go_on);
    let asked = AtomicUsize::new(0);
    let all_have_asked = Barrier::new(3);
    let (port, _requests) = serve_with(move |_, connection| {
        let is_first = asked.fetch_add(1, Ordering::Relaxed) == 0;
        // Its length only shows at the end.
        let head = "HTTP/1.1 200 OK\r\nCache-Control: max-age=1000\r\nConnection: close\r\n\r\n";
        connection.write_all(head.as_bytes())?;
        if is_first {
            let _ = go_on.lock().unwrap().recv();
            write_patiently(connection, &vec![b'a'; 60 * MB])?;
        } else {
            connection.write_all(b"a")?;
        }
        // Nobody gets to the end of an answer before all have asked for their own.
        if is_first {
            std::thread::sleep(LONG);
        } else {
            all_have_asked.wait();
        }
        Err(io::ErrorKind::ConnectionAborted.into())
    });
    let file = || start(get(port, "", "http://wait.example"));
    let _first = file();
    std::thread::sleep(Duration::from_secs(1));
    let others = [file(), file(), file()];
    std::thread::sleep(Duration::from_secs(1));
    first_may_go_on.send(()).unwrap();
    for answer in others {
        let answer = answer.recv_timeout(LONG / 2).unwrap();
        assert_eq!((answer.is_ok, answer.length), (true, 1));
    }
}

#[test]
fn whoever_waits_for_an_answer_gets_one() {
    let (port, _requests) = serve_with(|head, connection| {
        if head[0].contains("next") {
            return connection.write_all(&answer_with("", "next"));
        }
        let is_moved = head[0].contains("moved");
        let status = if is_moved { "301 Moved" } else { "200 OK" };
        let headers = "Location: /next\r\nCache-Control: max-age=1000\r\nContent-Length: 8";
        write!(connection, "HTTP/1.1 {status}\r\n{headers}\r\n\r\ntext")?;
        std::thread::sleep(Duration::from_secs(1));
        connection.write_all(b"text")
    });
    let file = |path| get(port, path, "http://waits.example");
    for first in [
        file("synchronous").synchronous(true),
        file("checked").integrity_metadata(HASH.to_owned()),
        file("moved"),
    ] {
        let mut second = file("");
        second.url = first.url.clone();
        let _first = start(first);
        // The answer has to be in the cache by then.
        std::thread::sleep(Duration::from_millis(500));
        assert!(send(second));
    }
}

#[test]
fn an_answer_that_breaks_off_is_an_error_and_is_not_stored() {
    let is_first = AtomicUsize::new(1);
    let (port, _requests) = serve_with(move |_, connection| {
        let headers = "Cache-Control: max-age=1000\r\nContent-Length: 8";
        write!(connection, "HTTP/1.1 200 OK\r\n{headers}\r\n\r\ntext")?;
        if is_first.swap(0, Ordering::Relaxed) == 1 {
            return Err(io::ErrorKind::ConnectionAborted.into());
        }
        connection.write_all(b"text")
    });
    let file = || start(get(port, "", "http://breaks.example"));
    assert!(!file().recv_timeout(LONG).unwrap().is_ok);
    let answer = file().recv_timeout(LONG).unwrap();
    assert_eq!((answer.is_ok, answer.length), (true, 8));

    // Without a length, nobody can tell. The connection breaks off because the body isn't read.
    let (port, _requests) = serve_with(|_, connection| {
        connection.write_all(b"HTTP/1.1 200 OK\r\n\r\ntext")?;
        std::thread::sleep(Duration::from_millis(500));
        Err(io::ErrorKind::ConnectionAborted.into())
    });
    let long = whole_body("long".repeat(100_000).leak());
    let answer = start(get(port, "", SITE).method(Method::POST).body(Some(long)));
    let answer = answer.recv_timeout(LONG).unwrap();
    assert_eq!((answer.is_ok, answer.length), (true, 4));
}

#[test]
fn a_cancelled_answer_does_not_wait_for_the_server() {
    let (sender, closed) = channel();
    let sender = Mutex::new(sender);
    let (port, _requests) = serve_with(move |_, connection| {
        connection.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\n\r\ntext")?;
        let _ = connection.read(&mut [0]);
        let _ = sender.lock().unwrap().send(());
        Err(io::ErrorKind::ConnectionAborted.into())
    });
    let request = get(port, "", SITE);
    let id = request.id;
    let answer = start(request);
    std::thread::sleep(Duration::from_millis(500));
    cancel_async_fetch(vec![id], &NETWORK.lock().unwrap());
    answer.recv_timeout(QUICK).unwrap();
    closed.recv_timeout(QUICK).unwrap();
}

/// Sends a part of an answer, and says when the browser closes the connection.
fn stall(connection: &mut TcpStream, status: &str, closed: &Mutex<Sender<()>>) -> io::Result<()> {
    write!(
        connection,
        "HTTP/1.1 {status}\r\nLocation: /end\r\nWWW-Authenticate: Basic\r\n\
         Cache-Control: max-age=1000\r\nContent-Length: 8\r\n\r\ntext"
    )?;
    let _ = connection.read(&mut [0]);
    let _ = closed.lock().unwrap().send(());
    Err(io::ErrorKind::ConnectionAborted.into())
}

#[test]
fn an_answer_ends_when_nobody_needs_it() {
    let (sender, closed) = channel();
    let sender = Mutex::new(sender);
    let asked = AtomicUsize::new(0);
    let (port, _requests) = serve_with(move |head, connection| {
        if head[0].contains("moved") {
            stall(connection, "302 Found", &sender)
        } else if head[0].contains("secret") && asked.fetch_add(1, Ordering::Relaxed) == 0 {
            stall(connection, "401 Unauthorized", &sender)
        } else if head[0].contains("private") {
            stall(connection, "200 OK", &sender)
        } else {
            connection.write_all(&answer_with("", "text"))
        }
    });
    let ask = |path| get(port, path, SITE);
    let mut secret = ask("secret").use_url_credentials(true);
    let address = format!("http://a:b@127.0.0.1:{port}/secret");
    secret.url =
        UrlWithBlobClaim::from_url_without_having_claimed_blob(ServoUrl::parse(&address).unwrap());
    for request in [ask("moved"), secret] {
        let answer = start(request).recv_timeout(QUICK).unwrap();
        assert_eq!((answer.is_ok, answer.length), (true, 4));
        closed.recv_timeout(QUICK).unwrap();
    }
    // The server doesn't let this site read the answer, so nothing of it may arrive there.
    for request in [
        ask("private").mode(RequestMode::CorsMode),
        ask("private").integrity_metadata(HASH.to_owned()),
    ] {
        let answer = start(request).recv_timeout(QUICK).unwrap();
        assert_eq!((answer.is_ok, answer.length), (false, 0));
        closed.recv_timeout(QUICK).unwrap();
    }
}

#[test]
fn a_cancelled_request_does_not_wait_for_the_one_before_it() {
    let (sender, closed) = channel();
    let sender = Mutex::new(sender);
    let (port, _requests) = serve_with(move |_, connection| stall(connection, "200 OK", &sender));
    let request = || get(port, "", "http://impatient.example");
    let _first = start(request());
    // The answer has to be in the cache by then.
    std::thread::sleep(Duration::from_millis(500));
    let second = request();
    let id = second.id;
    let answer = start(second);
    std::thread::sleep(Duration::from_millis(500));
    cancel_async_fetch(vec![id], &NETWORK.lock().unwrap());
    assert!(!answer.recv_timeout(QUICK).unwrap().is_ok);
    assert!(closed.try_recv().is_err());
}

#[test]
fn policies_do_not_tell_where_a_redirect_leads() {
    let (port, _requests) = serve_with(|head, connection| {
        if head[0].contains("start") {
            let status = "302 Found\r\nLocation: /secret";
            return write!(connection, "HTTP/1.1 {status}\r\nContent-Length: 0\r\n\r\n");
        }
        connection.write_all(&answer_with("", "text"))
    });
    let is_shown = |path, policy: &str| {
        let policy = policy.replace("OWN", &format!("http://127.0.0.1:{port}"));
        let mut container = PolicyContainer::default();
        container.set_csp_list(Some(CspList::parse(
            &format!("img-src {policy}"),
            PolicySource::Header,
            PolicyDisposition::Enforce,
        )));
        send(
            get(port, path, SITE)
                .destination(Destination::Image)
                .policy_container(container.into()),
        )
    };
    assert!(is_shown("start", "OWN/start OWN/guess"));
    assert!(!is_shown("start", "OWN/guess"));
    assert!(!is_shown("secret", "OWN/start"));
}

#[test]
fn policies_only_know_hashes_that_are_checked() {
    let (port, requests) =
        serve_with(|_, connection| connection.write_all(&answer_with("", &"a".repeat(10))));
    let runs = |allowed, integrity: String| {
        let mut container = PolicyContainer::default();
        container.set_csp_list(Some(CspList::parse(
            &format!("script-src '{allowed}'"),
            PolicySource::Header,
            PolicyDisposition::Enforce,
        )));
        send(
            get(port, "script", &format!("http://127.0.0.1:{port}"))
                .destination(Destination::Script)
                .integrity_metadata(integrity)
                .policy_container(container.into()),
        )
    };
    assert!(runs(HASH_OF_SMALL, HASH_OF_SMALL.to_owned()));
    assert!(!runs(HASH, HASH.to_owned()));
    for _ in 0..2 {
        requests.recv_timeout(QUICK).unwrap();
    }
    let upper = HASH.replace("sha", "SHA");
    for ignored in [upper, format!("x{HASH}"), format!("x?{HASH}")] {
        assert!(!runs(HASH, ignored));
    }
    assert_eq!(requests.try_iter().count(), 0);
}

#[test]
fn a_file_that_only_a_load_still_has_gets_no_address() {
    let send = |message| {
        let message = CoreResourceMsg::ToFileManager(message);
        NETWORK.lock().unwrap().send(message).unwrap();
    };
    let id = uuid::Uuid::new_v4();
    let origin = ServoUrl::parse("https://ended.example").unwrap().origin();
    let new_token = || {
        let (sender, answer) = generic_channel::channel().unwrap();
        send(FileManagerThreadMsg::GetTokenForFile(id, sender));
        answer.recv().unwrap().token
    };
    let file = BlobBuf {
        filename: None,
        type_string: String::new(),
        size: 0,
        bytes: vec![],
    };
    send(FileManagerThreadMsg::PromoteMemory(
        id,
        file,
        false,
        origin.clone(),
    ));
    let (sender, answers) = generic_channel::channel().unwrap();
    let activate = FileManagerThreadMsg::ActivateBlobURL;
    send(activate(id, sender.clone(), origin.clone()));
    assert!(answers.recv().unwrap().is_ok());
    assert!(new_token().is_some());

    let revoke = FileManagerThreadMsg::RevokeBlobURL;
    send(revoke(id, origin.clone(), sender.clone()));
    assert!(answers.recv().unwrap().is_ok());
    let release = FileManagerThreadMsg::DecRef;
    send(release(id, origin.clone(), sender.clone()));
    assert!(answers.recv().unwrap().is_ok());
    send(release(id, origin.clone(), sender.clone()));
    assert!(answers.recv().unwrap().is_err());
    send(activate(id, sender, origin));
    assert!(answers.recv().unwrap().is_err());
    assert_eq!(new_token(), None);
}

#[test]
fn nobody_can_replace_a_file_of_another_site() {
    let send = |message| {
        let message = CoreResourceMsg::ToFileManager(message);
        NETWORK.lock().unwrap().send(message).unwrap();
    };
    let id = uuid::Uuid::new_v4();
    let [own, other] = ["https://a.example", "https://b.example"]
        .map(|address| ServoUrl::parse(address).unwrap().origin());
    for (origin, text) in [(&own, "own"), (&other, "other")] {
        let file = BlobBuf {
            filename: None,
            type_string: String::new(),
            size: text.len() as u64,
            bytes: text.into(),
        };
        send(FileManagerThreadMsg::PromoteMemory(
            id,
            file,
            true,
            origin.clone(),
        ));
    }
    let (sender, answers) = channel();
    let answer = ProfiledCallback::new(move |message| {
        let _ = sender.send(message);
    });
    send(FileManagerThreadMsg::ReadFile(answer.unwrap(), id, own));
    let answer = answers.recv_timeout(Duration::from_secs(10)).unwrap();
    let Ok(Ok(ReadFileProgress::Meta(file))) = answer else {
        panic!("the file is gone: {answer:?}");
    };
    assert_eq!(file.bytes, b"own");
}

/// Hides two fields in the answers with this path, and blocks a WebSocket to it.
struct Hiding;

const HIDING: &str = "/hiding";

impl Blocker for Hiding {
    fn blocks(&self, load: &Load) -> bool {
        load.is_web_socket && load.url.path() == HIDING
    }

    fn is_dangerous(&self, _: Option<WebViewId>, _: &Url) -> Option<Later> {
        None
    }

    fn hidden_fields(&self, load: &Load) -> &'static [&'static str] {
        if load.url.path() == HIDING {
            &["ads", "adSlots"]
        } else {
            &[]
        }
    }

    fn style(&self, _: Option<&Host>, _: &Url, _: Option<&[String]>) -> Style {
        Style::default()
    }
}

#[test]
fn a_web_socket_can_be_blocked() {
    blocker::block_with(&Hiding);
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let request = get(server.local_addr().unwrap().port(), &HIDING[1..], SITE);
    let (_page, events) = ask_for_socket(request);
    let event = events.recv_timeout(LONG).unwrap();
    assert!(matches!(event, WebSocketNetworkEvent::Fail), "{event:?}");
    server.set_nonblocking(true).unwrap();
    assert!(server.accept().is_err(), "it was asked for");
}

/// Also if a name arrives in two parts. Programs stay as they are, because they use the names for
/// something else.
#[test]
fn fields_can_be_hidden_in_an_answer() {
    const PARTS: [&str; 4] = [
        r#"{"ads":1,"ad":"the ads","a":"\"ads\"","ad"#,
        r#"s":[],"#,
        r#""adSlot"#,
        r#"s":{}}"#,
    ];
    const HIDDEN: &str = r#"{"ad_":1,"ad":"the ads","a":"\"ad_\"","ad_":[],"adSlot_":{}}"#;
    let whole = PARTS.concat();
    blocker::block_with(&Hiding);
    for (path, kind, expected) in [
        (HIDING, "application/json; charset=UTF-8", HIDDEN),
        (HIDING, "Text/HTML", HIDDEN),
        (HIDING, "text/javascript", &whole),
        ("/other", "application/json", &whole),
    ] {
        let (port, _requests) = serve_with(move |_, connection| {
            let kind = format!("Content-Type: {kind}\r\n");
            let answer = answer_with(&kind, &PARTS.concat());
            let (start, mut rest) = answer.split_at(answer.len() - PARTS.concat().len());
            connection.write_all(start)?;
            for part in PARTS {
                connection.write_all(&rest[..part.len()])?;
                rest = &rest[part.len()..];
                std::thread::sleep(Duration::from_millis(50));
            }
            Ok(())
        });
        let (sender, results) = channel();
        let mut body = vec![];
        let callback = move |message| match message {
            FetchResponseMsg::ProcessResponseChunk(_, chunk) => body.extend_from_slice(&chunk),
            FetchResponseMsg::ProcessResponseEOF(..) => {
                let _ = sender.send(std::mem::take(&mut body));
            }
            _ => {}
        };
        let request = get(port, &path[1..], SITE);
        fetch_async(&NETWORK.lock().unwrap(), request, None, Box::new(callback));
        let body = String::from_utf8(results.recv_timeout(LONG).unwrap()).unwrap();
        assert_eq!(body, expected, "{path} {kind}");
    }
}
