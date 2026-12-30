/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The websocket handler has three main responsibilities:
//! 1) initiate the initial HTTP connection and process the response
//! 2) ensure any DOM requests for sending/closing are propagated to the network
//! 3) transmit any incoming messages/closing to the DOM
//!
//! In order to accomplish this, the handler uses two long-running loops, one for events from
//! the network and one for events from the DOM, using async/await to avoid the need for a
//! dedicated thread per websocket.

use std::io::ErrorKind;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_tungstenite::tokio::{ConnectStream, client_async_tls_with_connector_and_config};
use async_tungstenite::{WebSocketSender, WebSocketStream};
use bytes::Bytes;
use futures::stream::StreamExt;
use headers::{
    Authorization, Connection, HeaderMapExt, SecWebsocketKey, SecWebsocketVersion, Upgrade,
};
use http::HeaderMap;
use http::header::{self, HeaderName, HeaderValue};
use log::{debug, trace, warn};
use net_traits::request::{CacheMode, RedirectMode, RequestBuilder, RequestMode};
use net_traits::{CookieSource, MessageData, WebSocketDomAction, WebSocketNetworkEvent};
use profile_traits::generic_callback::GenericCallback as ProfileGenericCallback;
use servo_base::generic_channel::CallbackSetter;
use servo_url::ServoUrl;
use tokio::net::TcpStream;
use tokio::select;
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};
use tokio::sync::oneshot;
use tokio::time::{sleep, timeout};
use tokio_rustls::TlsConnector;
use tungstenite::error::{Error, ProtocolError, UrlError};
use tungstenite::handshake::client::Response;
use tungstenite::protocol::CloseFrame;
use tungstenite::protocol::frame::Frame;
use tungstenite::protocol::frame::coding::{CloseCode, Data, OpCode};
use tungstenite::{ClientRequestBuilder, Message};

use crate::async_runtime::spawn_task;
use crate::connector::TlsConfig;
use crate::cookie::ServoCookie;
use crate::hosts::replace_host;
use crate::http_cache::{ArrivingBody, Owner};
use crate::http_loader::{HttpState, LARGEST_PIECE};

/// What a message takes besides its data, roughly.
const MESSAGE_SIZE: usize = 512;

/// How long a server can still take what a page has sent before it was gone, and how long it can
/// take to answer a close frame.
const TIME_AFTER_PAGE: Duration = Duration::from_secs(10);

/// Create a Request object for the initial HTTP request.
/// This request contains `Origin`, `Sec-WebSocket-Protocol`, `Authorization`,
/// and `Cookie` headers as appropriate.
/// Returns an error if any header values are invalid or tungstenite cannot create
/// the desired request.
pub fn create_handshake_request(
    request: RequestBuilder,
    http_state: Arc<HttpState>,
) -> Result<net_traits::request::Request, Error> {
    let origin = request.url.origin();

    let mut headers = HeaderMap::new();
    headers.insert(
        "Origin",
        HeaderValue::from_str(request.url.origin().ascii_serialization().as_ref())?,
    );

    let host = format!(
        "{}",
        origin
            .host()
            .ok_or_else(|| Error::Url(UrlError::NoHostName))?
    );
    headers.insert("Host", HeaderValue::from_str(&host)?);

    // https://websockets.spec.whatwg.org/#concept-websocket-establish
    // 3. Append (`Upgrade`, `websocket`) to request’s header list.
    headers.typed_insert(Upgrade::websocket());

    // 4. Append (`Connection`, `Upgrade`) to request’s header list.
    headers.typed_insert(Connection::upgrade());

    // 5. Let keyValue be a nonce consisting of a randomly selected 16-byte value that has been
    // forgiving-base64-encoded and isomorphic encoded.
    let mut nonce: [u8; 16] = [0; 16];
    rand::fill(&mut nonce);
    let sec_websocket_key_header: SecWebsocketKey = nonce.into();

    // 6. Append (`Sec-WebSocket-Key`, keyValue) to request’s header list.
    headers.typed_insert(sec_websocket_key_header);

    // 7. Append (`Sec-WebSocket-Version`, `13`) to request’s header list.
    headers.typed_insert(SecWebsocketVersion::V13);

    // 8. For each protocol in protocols, combine (`Sec-WebSocket-Protocol`, protocol) in request’s
    // header list.
    let protocols = match request.mode {
        RequestMode::WebSocket {
            ref protocols,
            original_url: _,
        } => protocols,
        _ => unreachable!("How did we get here?"),
    };
    if !protocols.is_empty() {
        let protocols = protocols.join(",");
        headers.insert("Sec-WebSocket-Protocol", HeaderValue::from_str(&protocols)?);
    }

    let mut cookie_jar = http_state.cookie_jar.write();
    cookie_jar.remove_expired_cookies_for_url(&request.url);
    if let Some(cookie_list) = cookie_jar.cookies_for_url(&request.url, CookieSource::HTTP) {
        headers.insert("Cookie", HeaderValue::from_bytes(cookie_list.as_bytes())?);
    }

    if request.url.password().is_some() || request.url.username() != "" {
        headers.typed_insert(Authorization::basic(
            request.url.username(),
            request.url.password().unwrap_or(""),
        ));
    }
    // A stored redirect could lead to another site, which would then get these cookies.
    Ok(request
        .headers(headers)
        .url_list(vec![])
        .cache_mode(CacheMode::NoStore)
        .redirect_mode(RedirectMode::Error)
        .build())
}

/// Process an HTTP response resulting from a WS handshake.
/// This ensures that any `Cookie` or HSTS headers are recognized.
/// Returns an error if the protocol selected by the handshake doesn't
/// match the list of provided protocols in the original request.
fn process_ws_response(
    http_state: &HttpState,
    response: &Response,
    resource_url: &ServoUrl,
    protocols: &[String],
) -> Result<Option<String>, Error> {
    trace!("processing websocket http response for {}", resource_url);
    let mut protocol_in_use = None;
    if let Some(protocol_name) = response.headers().get("Sec-WebSocket-Protocol") {
        let protocol_name = protocol_name.to_str().unwrap_or("");
        if !protocols.is_empty() && !protocols.iter().any(|p| protocol_name == (*p)) {
            return Err(Error::Protocol(ProtocolError::InvalidHeader(Box::new(
                HeaderName::from_static("sec-websocket-protocol"),
            ))));
        }
        protocol_in_use = Some(protocol_name.to_string());
    }

    let mut jar = http_state.cookie_jar.write();
    // TODO(eijebong): Replace thise once typed headers settled on a cookie impl
    for cookie in response.headers().get_all(header::SET_COOKIE) {
        let cookie_bytes = cookie.as_bytes();
        if !ServoCookie::is_valid_name_or_value(cookie_bytes) {
            continue;
        }
        if let Ok(s) = std::str::from_utf8(cookie_bytes) &&
            let Some(cookie) =
                ServoCookie::from_cookie_string(s, resource_url, CookieSource::HTTP)
        {
            jar.push(cookie, resource_url, CookieSource::HTTP);
        }
    }

    http_state
        .hsts_list
        .write()
        .update_hsts_list_from_response(resource_url, response.headers());

    Ok(protocol_in_use)
}

enum DomMsg {
    Send(Bytes, Data, ArrivingBody),
    Close(Option<(u16, String)>),
}

/// Initialize a listener for DOM actions. These are routed from the IPC channel
/// to a tokio channel that the main WS client task uses to receive them.
/// The second channel gets a message if the connection has to end at once, and closes when the
/// page is gone.
fn setup_dom_listener(
    dom_action_receiver: CallbackSetter<WebSocketDomAction>,
    initiated_close: Arc<AtomicBool>,
    owner: Owner,
) -> (UnboundedReceiver<DomMsg>, oneshot::Receiver<()>) {
    let (sender, receiver) = unbounded_channel();
    let (stop, stopped) = oneshot::channel();
    let mut stop = Some(stop);

    dom_action_receiver.set_callback(move |message| {
        let Ok(dom_action) = message else {
            return warn!("Got a message for a websocket that isn't valid");
        };
        let mut send = |data: Bytes, kind| {
            let mut size = ArrivingBody::message(owner.clone());
            // Pages wait with what they send, so this is a very large message or a hacked page.
            if stop.is_some() && !size.grow(data.len() + MESSAGE_SIZE) {
                warn!("Closed a websocket, because its server doesn't take what the page sends");
                let _ = stop.take().map(|stop| stop.send(()));
            }
            if stop.is_some() {
                let _ = sender.send(DomMsg::Send(data, kind, size));
            }
        };
        match dom_action {
            WebSocketDomAction::Abort => {
                initiated_close.store(true, Ordering::SeqCst);
                let _ = stop.take().map(|stop| stop.send(()));
            },
            WebSocketDomAction::SendMessage(MessageData::Text(data)) => {
                send(data.into(), Data::Text)
            },
            WebSocketDomAction::SendMessage(MessageData::Binary(data)) => {
                send(data.into(), Data::Binary)
            },
            WebSocketDomAction::Close(code, reason) => {
                // Scripts can't use this code. It says that the page is gone, maybe after its own
                // close.
                if code == Some(CloseCode::Away.into()) {
                    stop = None;
                }
                if initiated_close.fetch_or(true, Ordering::SeqCst) {
                    return;
                }
                let frame = code.map(move |c| (c, reason.unwrap_or_default()));
                if let Err(e) = sender.send(DomMsg::Close(frame)) {
                    warn!("Error closing websocket: {:?}", e);
                }
            },
        }
    });

    (receiver, stopped)
}

/// Sends a message in parts, because the connection keeps a copy of each until it's gone, and the
/// space for the largest one until it ends.
async fn send_message(
    stream: &mut WebSocketSender<ConnectStream>,
    mut data: Bytes,
    mut kind: Data,
) -> Result<(), Error> {
    loop {
        let piece = data.split_to(data.len().min(LARGEST_PIECE));
        let frame = Frame::message(piece, OpCode::Data(kind), data.is_empty());
        stream.send(Message::Frame(frame)).await?;
        if data.is_empty() {
            return Ok(());
        }
        kind = Data::Continue;
    }
}

/// Listen for WS events from the DOM and the network until one side
/// closes the connection or an error occurs. Since this is an async
/// function that uses the select operation, it will run as a task
/// on the WS tokio runtime.
async fn run_ws_loop(
    mut dom_receiver: UnboundedReceiver<DomMsg>,
    resource_event_sender: ProfileGenericCallback<WebSocketNetworkEvent>,
    stream: WebSocketStream<ConnectStream>,
) {
    let is_closing = AtomicBool::new(false);
    let (mut sender, mut receiver) = stream.split();
    let write = async {
        while let Some(dom_msg) = dom_receiver.recv().await {
            match dom_msg {
                DomMsg::Send(data, kind, size) => {
                    if let Err(e) = send_message(&mut sender, data, kind).await {
                        warn!("error sending websocket message: {:?}", e);
                        // The server can have said why it ended the connection.
                        let has_ended = match e {
                            Error::Io(e) => matches!(
                                e.kind(),
                                ErrorKind::BrokenPipe |
                                    ErrorKind::ConnectionReset |
                                    ErrorKind::ConnectionAborted
                            ),
                            _ => true,
                        };
                        if has_ended {
                            sleep(TIME_AFTER_PAGE).await;
                        }
                        // Otherwise nobody knows how much was sent, so nothing may follow it.
                        break;
                    }
                    drop(size);
                    // An empty report tells the page that there's space for another message.
                    let _ = resource_event_sender
                        .send(WebSocketNetworkEvent::ReportCSPViolations(vec![]));
                },
                DomMsg::Close(frame) => {
                    is_closing.store(true, Ordering::SeqCst);
                    let frame = frame.map(|(code, reason)| CloseFrame {
                        code: code.into(),
                        reason: reason.into(),
                    });
                    if let Err(e) = sender.close(frame).await {
                        warn!("error closing websocket: {:?}", e);
                    }
                    // The server may never answer.
                    sleep(TIME_AFTER_PAGE).await;
                    break;
                },
            }
        }
    };
    let read = async {
        loop {
            let ws_msg = receiver.next().await;
            trace!("processing WS stream: {:?}", ws_msg);
            let msg = match ws_msg {
                Some(Ok(msg)) => msg,
                Some(Err(e)) => {
                    warn!("Error in WebSocket communication: {:?}", e);
                    let _ = resource_event_sender.send(WebSocketNetworkEvent::Fail);
                    break;
                },
                None => {
                    warn!("Error in WebSocket communication");
                    let _ = resource_event_sender.send(WebSocketNetworkEvent::Fail);
                    break;
                },
            };
            match msg {
                // The page doesn't want these any more, and may not even read them.
                Message::Text(_) | Message::Binary(_) if is_closing.load(Ordering::SeqCst) => {},
                Message::Text(s) => {
                    let message = MessageData::Text(s.as_str().to_owned());
                    if let Err(e) =
                        resource_event_sender.send(WebSocketNetworkEvent::MessageReceived(message))
                    {
                        warn!("Error sending websocket notification: {:?}", e);
                        break;
                    }
                },

                Message::Binary(v) => {
                    let message = MessageData::Binary(v.to_vec());
                    if let Err(e) =
                        resource_event_sender.send(WebSocketNetworkEvent::MessageReceived(message))
                    {
                        warn!("Error sending websocket notification: {:?}", e);
                        break;
                    }
                },

                Message::Ping(_) | Message::Pong(_) => {},

                Message::Close(frame) => {
                    let (reason, code) = match frame {
                        Some(frame) => (frame.reason, Some(frame.code.into())),
                        None => ("".into(), None),
                    };
                    debug!("Websocket connection closing due to ({:?}) {}", code, reason);
                    let _ = resource_event_sender
                        .send(WebSocketNetworkEvent::Close(code, reason.to_string()));
                    // Sends the answer, and waits until the server ends the connection.
                    let _ = timeout(TIME_AFTER_PAGE, receiver.next()).await;
                    break;
                },

                Message::Frame(_) => {
                    warn!("Unexpected websocket frame message");
                },
            }
        }
    };
    // Neither may wait for the other, because some servers only read on once their own messages
    // are taken.
    select! {
        _ = write => {
            let _ = resource_event_sender.send(WebSocketNetworkEvent::Fail);
        },
        _ = read => {},
    }
}

/// Initiate a new async WS connection. Returns an error if the connection fails
/// for any reason, or if the response isn't valid. Otherwise, the endless WS
/// listening loop will be started.
pub(crate) async fn start_websocket(
    http_state: Arc<HttpState>,
    resource_event_sender: ProfileGenericCallback<WebSocketNetworkEvent>,
    protocols: &[String],
    client: &net_traits::request::Request,
    tls_config: TlsConfig,
    dom_action_receiver: CallbackSetter<WebSocketDomAction>,
) -> Result<Response, Error> {
    trace!("starting WS connection to {}", client.url());

    let initiated_close = Arc::new(AtomicBool::new(false));
    let (dom_receiver, mut stopped) = setup_dom_listener(
        dom_action_receiver,
        initiated_close.clone(),
        Owner::of_socket(client),
    );

    let url = client.url();
    let host = replace_host(url.host_str().expect("URL has no host"));
    let mut net_url = client.url().into_url();
    net_url
        .set_host(Some(&host))
        .map_err(|e| Error::Url(UrlError::UnableToConnect(e.to_string())))?;

    let domain = net_url
        .host()
        .ok_or_else(|| Error::Url(UrlError::NoHostName))?;
    let port = net_url
        .port_or_known_default()
        .ok_or_else(|| Error::Url(UrlError::UnableToConnect("Unknown port".into())))?;

    // Race the entire connection attempt (including DNS, TCP and TLS) against
    // cancellation, so a stalled handshake cannot retain the DOM callback.
    let connection = async {
        let try_socket = TcpStream::connect((&*domain.to_string(), port)).await;
        let socket = try_socket.map_err(Error::Io)?;
        let connector = TlsConnector::from(Arc::new(tls_config));

        // TODO(pylbrecht): move request conversion to a separate function
        let scheme = if url.scheme() == "https" { "wss" } else { "ws" };
        let mut handshake_url = url.clone();
        handshake_url.as_mut_url().set_scheme(scheme).unwrap();
        let mut builder =
            ClientRequestBuilder::new(handshake_url.as_str().parse().expect("unable to parse URI"));
        for (key, value) in client.headers.iter() {
            // The library refuses to connect if a header has other characters. Only cookies can.
            let value = String::from_utf8_lossy(value.as_bytes());
            let parts: Vec<_> = value.split("; ").filter(|part| part.is_ascii()).collect();
            if !parts.is_empty() {
                builder = builder.with_header(key.as_str(), parts.join("; "));
            }
        }

        client_async_tls_with_connector_and_config(builder, socket, Some(connector), None).await
    };
    let (stream, response) = select! {
        biased;
        // Dropping `connection` releases the pending socket.
        _ = &mut stopped => return Err(Error::ConnectionClosed),
        result = connection => result?,
    };

    let protocol_in_use = process_ws_response(&http_state, &response, &url, protocols)?;

    if !initiated_close.load(Ordering::SeqCst) {
        if resource_event_sender
            .send(WebSocketNetworkEvent::ConnectionEstablished { protocol_in_use })
            .is_err()
        {
            return Ok(response);
        }

        trace!("about to start ws loop for {}", url);
        spawn_task(async move {
            let page = resource_event_sender.clone();
            select! {
                _ = run_ws_loop(dom_receiver, resource_event_sender, stream) => {},
                // The server may never take the rest.
                _ = async {
                    if stopped.await.is_err() {
                        sleep(TIME_AFTER_PAGE).await;
                    }
                } => {
                    let _ = page.send(WebSocketNetworkEvent::Fail);
                },
            }
        });
    } else {
        trace!("client closed connection for {}, not running loop", url);
    }
    Ok(response)
}
