//! What the vault keeps.

use std::mem::{Discriminant, discriminant};

use serde::{Deserialize, Serialize};

pub use crate::protocol::ItemId;
use crate::secret::{SecretBytes, SecretString};

impl ItemId {
    pub fn random() -> Self {
        Self(crate::crypto::random_array())
    }

    /// For another version of the item, if both have to be told apart.
    pub fn renewed(self) -> Self {
        let mut id = Self::random();
        id.0[..8].copy_from_slice(&self.family());
        id
    }

    /// The same in all versions of an item.
    pub fn family(self) -> [u8; 8] {
        let [a, b, c, d, e, f, g, h, ..] = self.0;
        [a, b, c, d, e, f, g, h]
    }
}

/// Which pages a saved address covers. These are the same choices as in 1Password.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Matching {
    /// Every page of the website, such as `login.example.com` for `example.com`.
    #[default]
    WholeSite,
    /// Only the same host and port.
    ExactHost,
    Never,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Address {
    /// The full address, such as `https://example.com/login`.
    pub url: String,
    pub matching: Matching,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Login {
    pub name: String,
    pub addresses: Vec<Address>,
    /// Related websites that the person allowed this login on, as hosts.
    pub approved_sites: Vec<String>,
    pub username: String,
    pub password: SecretString,
    pub note: SecretString,
    /// Passwords that this one replaced, the newest first, in case the website never took the
    /// new one.
    pub previous: Vec<Previous>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Previous {
    pub password: SecretString,
    /// Seconds since 1970.
    pub replaced: u64,
}

impl Login {
    pub const MOST_PREVIOUS: usize = 5;

    /// Changes the password, and keeps the old one.
    pub fn replace_password(&mut self, new: SecretString) {
        if self.password == new {
            return;
        }
        let password = std::mem::replace(&mut self.password, new);
        if !password.reveal().is_empty() {
            let replaced = now();
            self.previous.insert(0, Previous { password, replaced });
            self.previous.truncate(Self::MOST_PREVIOUS);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Algorithm {
    MlDsa44,
    MlDsa65,
    MlDsa87,
    /// Ordinary elliptic curves, which a quantum computer could break.
    Es256,
}

impl Algorithm {
    pub fn is_quantum_safe(self) -> bool {
        self != Self::Es256
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Passkey {
    /// The site that the passkey belongs to, such as `example.com`.
    pub rp_id: String,
    pub rp_name: String,
    pub user_handle: Vec<u8>,
    pub user_name: String,
    pub user_display_name: String,
    pub credential_id: Vec<u8>,
    pub algorithm: Algorithm,
    /// The seed for ML-DSA, and PKCS#8 for ES256.
    pub private_key: SecretBytes,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Item {
    Login(Login),
    Passkey(Passkey),
    /// The person wants no offers to save a login on this website: see [`crate::sites::website`].
    NeverSave {
        site: String,
    },
}

/// What is known about an item without decrypting it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Summary {
    pub id: ItemId,
    pub about: About,
    /// Seconds since 1970.
    pub changed: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum About {
    Login {
        name: String,
        username: String,
        addresses: Vec<Address>,
        approved_sites: Vec<String>,
    },
    Passkey {
        rp_id: String,
        user_name: String,
        credential_id: Vec<u8>,
        algorithm: Algorithm,
    },
    NeverSave {
        site: String,
    },
}

impl Item {
    pub fn about(&self) -> About {
        match self {
            Self::Login(login) => About::Login {
                name: login.name.clone(),
                username: login.username.clone(),
                addresses: login.addresses.clone(),
                approved_sites: login.approved_sites.clone(),
            },
            Self::Passkey(passkey) => About::Passkey {
                rp_id: passkey.rp_id.clone(),
                user_name: passkey.user_name.clone(),
                credential_id: passkey.credential_id.clone(),
                algorithm: passkey.algorithm,
            },
            Self::NeverSave { site } => About::NeverSave { site: site.clone() },
        }
    }
}

impl About {
    /// What it looks like in a list: its kind and its two names. Addresses don't count.
    pub fn look(&self) -> (Discriminant<Self>, &str, &str) {
        let (name, user_name) = match self {
            Self::Login { name, username, .. } => (name, username.as_str()),
            Self::Passkey {
                rp_id, user_name, ..
            } => (rp_id, user_name.as_str()),
            Self::NeverSave { site } => (site, ""),
        };
        (discriminant(self), name, user_name)
    }
}

/// Everything in a vault except the saved sign-ins, for backups and for moving to another
/// computer.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Contents {
    /// Seconds since 1970.
    pub made: u64,
    pub items: Vec<Entry>,
    /// The backup keys of earlier recovery codes, so that a restored vault still knows which
    /// backups should be gone.
    pub replaced_backup_keys: Vec<SecretBytes>,
    pub history: History,
}

impl Contents {
    /// All that the person could miss, so without [`Item::NeverSave`].
    pub fn logins_and_passkeys(&self) -> impl Iterator<Item = &Entry> {
        (self.items.iter()).filter(|entry| !matches!(entry.item, Item::NeverSave { .. }))
    }
}

/// Tells which backups are older states of a vault. Others may have something that exists nowhere
/// else, even if the same recovery code opens them: another computer may have made them.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct History {
    /// Random, and new for each vault, also for one that was restored. It's in all backups that the
    /// vault makes.
    pub line: [u8; 16],
    /// The salts of the backups that were there when the vault was restored.
    pub before: Vec<[u8; 32]>,
    /// All of those stay until the person confirms that nothing is missing.
    pub keeps_before: bool,
}

impl History {
    /// For a new vault.
    pub fn begin() -> Self {
        Self {
            line: crate::crypto::random_array(),
            ..Self::default()
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub id: ItemId,
    /// Seconds since 1970. If two computers changed the same item, this tells which was later.
    pub changed: u64,
    pub item: Item,
}

impl Entry {
    /// For an item that wasn't in any vault yet.
    pub fn new(item: Item) -> Self {
        Self {
            id: ItemId::random(),
            changed: now(),
            item,
        }
    }
}

pub fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |time| time.as_secs())
}
