//! The passkeys that websites ask for, on the window's side. The vault makes and keeps them, and asks
//! the person each time. See `docs/passkeys.md`.

use std::sync::Arc;
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::thread;

use aws_lc_rs::digest::{SHA256, digest};
use base64::Engine as _;
use base64::prelude::BASE64_URL_SAFE_NO_PAD;
use constellation::passkeys::{self, Asked, Reply};
use constellation::questions::Asker;
use rustybrowser_vault::protocol::{Answer, Origins, Reason, Request};
use servo::WebViewId;
use servo_constellation_traits::{NewPasskey, PasskeyAnswer, PasskeySignature, PasskeyWish};
use url::Url;

use crate::shown_text::Address;
use crate::vault::Vault;

pub struct Passkeys {
    vault: &'static Vault,
    /// Calls the window's thread.
    wake: Arc<dyn Fn() + Send + Sync>,
    /// What the vault works on. That can take minutes, because it asks the person. There is one at a
    /// time.
    waiting: Option<(Waiting, Receiver<Option<Answer>>)>,
}

struct Waiting {
    from: From,
    client_data: String,
    creates: bool,
}

/// Where the answer goes.
struct From {
    tab: WebViewId,
    asker: Asker,
    /// The website, as the person knows it.
    site: String,
    reply: Reply,
}

/// Why there is no passkey, if the person doesn't know it yet. The page only hears of it once they
/// have closed this. Otherwise it could tell from the time whether they have a passkey for it.
pub struct Refusal {
    pub tab: WebViewId,
    pub asker: Asker,
    pub title: String,
    pub text: &'static str,
    pub reply: Reply,
}

impl Passkeys {
    /// There can only be one, because it hears from the pages from now on.
    pub fn new(vault: &'static Vault, wake: impl Fn() + Send + Sync + 'static) -> Self {
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(wake);
        let waker = wake.clone();
        passkeys::ASKED.listen(move || waker());
        Self {
            vault,
            wake,
            waiting: None,
        }
    }

    /// Whether the vault works on something for one of these pages.
    pub fn is_waiting(&self, for_page: impl Fn(WebViewId, &Asker) -> bool) -> bool {
        let is_for = |(waiting, _): &(Waiting, _)| for_page(waiting.from.tab, &waiting.from.asker);
        self.waiting.as_ref().is_some_and(is_for)
    }

    /// Asks the vault for what a page wants, if the person sees that page and isn't busy, and passes
    /// on the answer.
    pub fn look(
        &mut self,
        is_busy: bool,
        is_seen: impl Fn(WebViewId, &Asker) -> bool,
    ) -> Option<Refusal> {
        if let Some(asked) = passkeys::ASKED.take()
            && !is_busy
            && self.waiting.is_none()
            && is_seen(asked.tab, &asked.asker)
        {
            return self.ask(asked);
        }
        let (_, answer) = self.waiting.as_ref()?;
        let answer = match answer.try_recv() {
            Err(TryRecvError::Empty) => return None,
            answer => answer.ok().flatten(),
        };
        let (waiting, _) = self.waiting.take()?;
        pass_on(waiting, answer)
    }

    fn ask(&mut self, asked: Asked) -> Option<Refusal> {
        let origin = asked.origins.last()?;
        let site = Address::of(&Url::parse(origin).ok()?).site;
        let from = From {
            tab: asked.tab,
            asker: asked.asker,
            site,
            reply: asked.answer,
        };
        let creates = matches!(asked.request.wish, PasskeyWish::Create { .. });
        let client_data = client_data(creates, &asked.request.challenge, origin);
        let page = Origins {
            from_the_tab: asked.origins,
        };
        let rp_id = asked.request.site;
        let request = match asked.request.wish {
            PasskeyWish::Create {
                on_security_key: true,
                ..
            } => {
                let title = "Security keys don't work yet".into();
                let text = "This website wants a key that you can carry around. RustyBrowser can only \
                            make passkeys that stay in its vault.";
                return Some(from.refuse(title, text));
            }
            PasskeyWish::Create {
                site_name,
                user_handle,
                user_name,
                user_display_name,
                algorithms,
                excluded,
                ..
            } => Request::CreatePasskey {
                page,
                rp_id,
                rp_name: site_name,
                user_handle,
                user_name,
                user_display_name,
                algorithms,
                excluded,
            },
            PasskeyWish::Use { allowed } => {
                let hash = digest(&SHA256, client_data.as_bytes());
                Request::SignWithPasskey {
                    page,
                    rp_id,
                    allowed,
                    client_data_hash: hash.as_ref().try_into().ok()?,
                }
            }
        };
        let (sender, answer) = channel();
        let (vault, wake) = (self.vault, self.wake.clone());
        thread::spawn(move || {
            let _ = sender.send(vault.ask(&request, true));
            wake();
        });
        let waiting = Waiting {
            from,
            client_data,
            creates,
        };
        self.waiting = Some((waiting, answer));
        None
    }
}

impl From {
    fn refuse(self, title: String, text: &'static str) -> Refusal {
        Refusal {
            tab: self.tab,
            asker: self.asker,
            title,
            text,
            reply: self.reply,
        }
    }
}

fn pass_on(waiting: Waiting, answer: Option<Answer>) -> Option<Refusal> {
    let Waiting {
        from,
        client_data,
        creates,
    } = waiting;
    let client_data = client_data.into_bytes();
    let answer = match answer {
        Some(Answer::PasskeyCreated {
            credential_id,
            attestation_object,
            authenticator_data,
            public_key_cose,
            public_key_der,
            ..
        }) => PasskeyAnswer::Created {
            client_data,
            passkey: NewPasskey {
                id: credential_id,
                attestation_object,
                authenticator_data,
                public_key: public_key_der,
                algorithm: algorithm(&public_key_cose)?,
            },
        },
        Some(Answer::PasskeySignature {
            credential_id,
            authenticator_data,
            signature,
            user_handle,
        }) => PasskeyAnswer::Signed {
            client_data,
            signature: PasskeySignature {
                id: credential_id,
                authenticator_data,
                signature,
                user_handle,
            },
        },
        Some(Answer::Refused(Reason::AlreadyThere)) => PasskeyAnswer::AlreadyThere,
        // The person knows, because they did it themselves.
        Some(Answer::Refused(Reason::Declined)) => PasskeyAnswer::Refused,
        answer => {
            let title = if creates {
                format!("There is no new passkey for {}", from.site)
            } else {
                format!("There is no passkey for {}", from.site)
            };
            return Some(from.refuse(title, why(creates, answer)));
        }
    };
    from.reply.send(answer);
    None
}

fn why(creates: bool, answer: Option<Answer>) -> &'static str {
    match answer {
        Some(Answer::Refused(Reason::Paused)) => {
            "The vault is paused. You can unlock it in its own window."
        }
        Some(Answer::Refused(Reason::NotFound)) if creates => {
            "There is no vault yet. The key at the right end of the bar shows where to make one."
        }
        Some(Answer::Refused(Reason::NotFound)) => {
            "The vault has none that this website accepts. You may have to sign in another way."
        }
        Some(Answer::Refused(Reason::NotAllowed)) => {
            "Passkeys only work on websites with an encrypted connection."
        }
        _ if creates => "The vault couldn't make one that this website accepts.",
        _ => "The vault couldn't look for one.",
    }
}

/// Says what is signed and where. The website checks it, so that nobody can use a signature for
/// another one: <https://www.w3.org/TR/webauthn-3/#clientdatajson-serialization>
fn client_data(creates: bool, challenge: &[u8], origin: &str) -> String {
    let kind = if creates { "create" } else { "get" };
    let challenge = BASE64_URL_SAFE_NO_PAD.encode(challenge);
    let origin = serde_json::Value::from(origin);
    // An order that some websites count on.
    format!(
        r#"{{"type":"webauthn.{kind}","challenge":"{challenge}","origin":{origin},"crossOrigin":false}}"#
    )
}

/// The number of the algorithm in a COSE key. It's the second entry in all that the vault makes, after
/// the kind of key, because the entries are sorted.
fn algorithm(key: &[u8]) -> Option<i32> {
    match key {
        [_, 1, _, 3, rest @ ..] => match rest {
            [small @ 0x20..=0x37, ..] => Some(-1 - i32::from(small - 0x20)),
            [0x38, byte, ..] => Some(-1 - i32::from(*byte)),
            _ => None,
        },
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use servo_constellation_traits::PasskeyRequest;

    use super::*;

    #[test]
    fn a_page_can_only_ask_for_what_a_website_needs() {
        let request = |challenge, wish| PasskeyRequest {
            challenge: vec![0; challenge],
            site: "example.com".into(),
            wish,
        };
        let uses = |ids: usize, length| PasskeyWish::Use {
            allowed: vec![vec![0; length]; ids],
        };
        assert!(request(32, uses(256, 1023)).fits());
        assert!(!request(32, uses(257, 1)).fits());
        assert!(!request(32, uses(1, 1024)).fits());
        assert!(!request(16 * 1024 + 1, uses(0, 0)).fits());

        let creates = |name: &str, user| PasskeyWish::Create {
            site_name: name.into(),
            user_handle: vec![0; user],
            user_name: String::new(),
            user_display_name: String::new(),
            algorithms: vec![-7],
            excluded: vec![],
            on_security_key: false,
        };
        let long = "€".repeat(100);
        assert!(!request(32, creates(&long, 64)).fits());
        let short = PasskeyRequest::new_name(&long);
        assert_eq!(short, "€".repeat(85));
        assert!(request(32, creates(&short, 64)).fits());
        assert!(!request(32, creates(&short, 65)).fits());
    }

    #[test]
    fn the_client_data_is_written_as_websites_expect() {
        assert_eq!(
            client_data(false, &[0xfb, 0xff, 1], "https://example.com"),
            r#"{"type":"webauthn.get","challenge":"-_8B","origin":"https://example.com","crossOrigin":false}"#
        );
        let new = client_data(true, b"", "https://example.com:8443");
        assert!(new.starts_with(r#"{"type":"webauthn.create","challenge":"","#));
        assert!(new.contains(r#""origin":"https://example.com:8443""#));
    }

    #[test]
    fn the_algorithm_of_a_key_is_found() {
        // The beginnings of keys for ES256, and for ML-DSA 44 and 87.
        for (key, number) in [
            (&[0xa5, 1, 2, 3, 0x26, 0x20][..], Some(-7)),
            (&[0xa3, 1, 7, 3, 0x38, 0x2f, 0x20], Some(-48)),
            (&[0xa3, 1, 7, 3, 0x38, 0x31, 0x20], Some(-50)),
            (&[0xa3, 1, 7, 3], None),
            (&[0xa3, 1, 7, 4, 0x26], None),
            (&[], None),
        ] {
            assert_eq!(algorithm(key), number, "{key:?}");
        }
    }
}
