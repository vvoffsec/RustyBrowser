//! What the browser can ask the vault. This is the whole list: nothing here gives out more than
//! one password, and the keys and the list of everything never leave the vault.
//!
//! The browser says which page is asking, from its own records and never from what the page says.
//!
//! Every request that finds out something about a website counts that website, and there is a
//! limit for a few minutes. After it the person has to prove who they are, or the answer is
//! `Locked` if the request doesn't ask them. While all questions are paused, the answer to all of
//! these is `Paused`, whether there is anything for the website or not.

use std::fmt;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::launch::MESSAGE_LIMIT;
use crate::secret::{self, SecretBytes, SecretString};
use crate::{Error, Result};

/// Names a password or passkey in the vault.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ItemId(pub [u8; 16]);

impl fmt::Debug for ItemId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0
            .iter()
            .try_for_each(|byte| write!(formatter, "{byte:02x}"))
    }
}

/// The page, or the frame in it, that a request is about.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Origins {
    /// Such as `https://login.example.com`. The first is the one in the address bar, then come all
    /// frames on the way down, and the last is the one that asks. A page without frames has one.
    /// None may be left out, not even one without a real origin, which is written as `null`.
    pub from_the_tab: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "program", derive(PartialEq, Eq))]
pub enum Request {
    /// Never asks the person anything.
    Status,
    /// The logins that fit a page.
    ///
    /// With `ask` off, the person is never asked anything, and the answer is `Locked` if they would
    /// have to be. Use that when a page has a login form, and offer to unlock the vault in the
    /// browser's own window then. Turn `ask` on only after the person has clicked on that offer:
    /// otherwise any page could make the vault ask for the master password.
    FindLogins {
        page: Origins,
        ask: bool,
    },
    /// Only after the person chose this login. May ask them.
    FillLogin {
        page: Origins,
        id: ItemId,
    },
    /// Always asks the person. Replaces the password of a login with this user name, if there is
    /// one for exactly this host. If `NewLogin` has made up this password there, and that login has no
    /// user name yet, it gets this one. Any other login stays as it is, and this makes a new one.
    SaveLogin {
        page: Origins,
        username: String,
        password: SecretString,
    },
    /// Makes up a password for a new login on this page, saves it, and answers with it. Always asks
    /// the person. The login has no user name, because the page may not have one yet. If the page takes
    /// fewer than 12 characters, the answer is `Invalid`.
    NewLogin {
        page: Origins,
        /// How many characters the page takes.
        longest: u32,
    },
    /// Gives a login its user name that `NewLogin` has made up for exactly this host since the vault
    /// started, if it has this password and no user name yet. That works once for each. Otherwise the
    /// answer is `NotFound`. Never asks the person anything.
    NameLogin {
        page: Origins,
        username: String,
        password: SecretString,
    },
    /// Whether to offer to save a login of this page. The person can say "never" when the vault asks
    /// whether to save one. Never asks the person anything.
    MaySaveLogin {
        page: Origins,
    },
    /// Always asks the person. An older passkey with the same `rp_id` and `user_handle` stays until
    /// the person removes it.
    CreatePasskey {
        page: Origins,
        /// As in `SignWithPasskey`.
        challenge: String,
        rp_id: String,
        rp_name: String,
        user_handle: Vec<u8>,
        user_name: String,
        user_display_name: String,
        /// The COSE numbers of the algorithms that the site accepts, the best one first.
        algorithms: Vec<i32>,
        /// Passkeys that the site knows already, and doesn't want a second time.
        excluded: Vec<Vec<u8>>,
    },
    /// The passkeys of a website, for a login field that takes one too. To sign in with the one that
    /// the person picks, send `SignWithPasskey` with only that one allowed. Never asks the person
    /// anything, so send `FindLogins` with `ask` first.
    FindPasskeys {
        page: Origins,
        rp_id: String,
    },
    SignWithPasskey {
        page: Origins,
        /// What the website wants to have signed, in base64url without `=`. The vault adds which page
        /// it is, so that the signature is only good for the page that the person has seen.
        challenge: String,
        rp_id: String,
        /// The passkeys that the site accepts. Empty means any.
        allowed: Vec<Vec<u8>>,
    },
    /// Whether it's worth asking for the sign-in of a site. Never asks the person anything. After
    /// very many sites the answer is `Locked`. `LoadSignIn` asks who is there then. After a no to
    /// that, it's `Paused` until the vault is unlocked in another way.
    ///
    /// In this and the next requests, `site` is an origin such as `https://example.com`.
    MightHaveSignIn {
        site: String,
    },
    /// Asks for the master password if the sign-ins are locked. That doesn't open the passwords.
    /// The person is asked only once: if they don't want to, or it fails, the answer is `Paused` for
    /// all sites until they unlock the vault for something else. The same goes for very many sites.
    LoadSignIn {
        site: String,
    },
    /// This and the next one work during a pause and don't count, so that nothing is lost.
    ///
    /// Saves the cookies of each site. Send as many at once as fit into a message, above all when
    /// the browser closes: every request writes the whole file.
    SaveSignIns {
        sites: Vec<(String, SecretBytes)>,
    },
    RemoveSignIn {
        site: String,
    },
    /// Removes those of all sites. This also works while they are locked, and asks nothing. It ends no
    /// pause, and doesn't answer for the person whether the opened vault is the right one.
    RemoveSignIns,
    /// Locks the passwords and passkeys. The sign-ins stay open until the vault ends.
    Lock,
    /// Brings the vault's own window to the front, for when the person wants to see their passwords.
    /// The answer is always `Done`, also if it's too early for that: only once a second, and not
    /// right after a question.
    ShowWindow,
    /// Whether the vault's window is dark. Without this, or with `None`, the system decides. The
    /// answer is always `Done`.
    SetTheme {
        is_dark: Option<bool>,
    },
    /// Brings an open question to the front, if its window isn't there. Has no answer, so it can come
    /// at any time, also while the vault still works on another request. At most once a second, and ten
    /// times until the person does something, such as typing a wrong password. Does nothing while Windows
    /// Hello or Touch ID is open.
    Raise,
    /// The browser closes, so an open question is over, and the vault asks nothing until it ends. Other
    /// requests still work. Has no answer either. Nobody can close Windows Hello or Touch ID.
    EndQuestions,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "program", derive(PartialEq, Eq))]
pub enum Answer {
    Done,
    Status {
        /// Whether there is a vault at all.
        exists: bool,
        items_open: bool,
        sign_ins_open: bool,
    },
    Logins {
        /// The best ones first: those for this host, then for its website, then for related ones,
        /// and of each the newest first.
        offers: Vec<Offer>,
        /// There are more that fit, but too many to offer.
        more: bool,
    },
    Login {
        username: String,
        password: SecretString,
    },
    MaySaveLogin(bool),
    Saved {
        id: ItemId,
        /// Whether the automatic backup worked too.
        backed_up: bool,
    },
    PasskeyCreated {
        client_data: String,
        credential_id: Vec<u8>,
        attestation_object: Vec<u8>,
        authenticator_data: Vec<u8>,
        public_key_cose: Vec<u8>,
        public_key_der: Vec<u8>,
        backed_up: bool,
    },
    Passkeys {
        /// The newest first.
        offers: Vec<PasskeyOffer>,
        /// There are more, but too many to offer.
        more: bool,
    },
    PasskeySignature {
        client_data: String,
        credential_id: Vec<u8>,
        authenticator_data: Vec<u8>,
        signature: Vec<u8>,
        user_handle: Vec<u8>,
    },
    MightHaveSignIn(bool),
    SignIn(Option<SecretBytes>),
    SignInsSaved {
        /// The sites that weren't saved, because they, their domain or all sites together have too
        /// much, or because they aren't an origin. All others are saved.
        refused: Vec<String>,
    },
    Refused(Reason),
}

/// A login that fits the page, without its password. The texts are cleaned and shortened to be
/// shown. The exact user name comes with the password.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Offer {
    pub id: ItemId,
    pub name: String,
    pub username: String,
    /// It was saved for a related website. The vault asks the person before it fills it here.
    pub from_related_site: bool,
}

/// A passkey that the person can sign in with.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PasskeyOffer {
    pub credential_id: Vec<u8>,
    /// Cleaned and shortened to be shown.
    pub username: String,
    /// There is a newer one for the same account. The website may not take this one any more.
    pub is_replaced: bool,
}

/// Why there is no answer. The browser must not tell pages which one it was: they could find out
/// what is in the vault.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Reason {
    /// The request makes no sense.
    Invalid,
    /// The person would have to unlock it or type the master password, and this request doesn't
    /// ask them.
    Locked,
    /// The person said no, or didn't prove who they are.
    Declined,
    /// The person said no, and that they never want to be asked that on this website.
    Never,
    /// The person said no several times, or it failed, so they aren't asked again for a while. If
    /// they want to go on, they can unlock the vault in its own window, which ends all pauses. Only
    /// sign-ins that don't fit the vault wait until the person has decided about them there.
    Paused,
    /// The page may not have this.
    NotAllowed,
    NotFound,
    /// The site knows a passkey from this vault already.
    AlreadyThere,
    /// Something is broken, such as the disk or the vault file.
    Failed,
}

/// Writes a message into memory that is wiped afterwards.
pub fn encode(message: &impl Serialize) -> Result<Zeroizing<Vec<u8>>> {
    secret::encode(message, MESSAGE_LIMIT).ok_or(Error::Refused("the message can't be sent"))
}

pub fn decode<T: DeserializeOwned>(data: &[u8]) -> Result<T> {
    secret::decode(data).ok_or(Error::Damaged("a message makes no sense"))
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn messages_arrive_unchanged() {
        let request = Request::SaveLogin {
            page: Origins {
                from_the_tab: vec!["https://example.com".into()],
            },
            username: "someone".into(),
            password: "a password".into(),
        };
        let data = encode(&request).unwrap();
        assert_eq!(decode::<Request>(&data).unwrap(), request);

        let longer = [data.as_slice(), &[0]].concat();
        assert!(decode::<Request>(&longer).is_err());
        for size in 0..data.len() {
            assert!(decode::<Request>(&data[..size]).is_err());
        }
    }

    proptest! {
        #[test]
        fn any_bytes_are_safe(data in proptest::collection::vec(any::<u8>(), 0..300)) {
            let _ = decode::<Request>(&data);
            let _ = decode::<Answer>(&data);
        }
    }
}
