//! Makes passkeys and signs in with them: the authenticator of WebAuthn Level 3.
//!
//! Nothing here asks the person anything. Callers do that first, and only call [`create`] or
//! [`sign`] once the person has agreed.

use std::convert::Infallible;

use aws_lc_rs::encoding::AsDer;
use aws_lc_rs::error::Unspecified;
use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::signature::{
    ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, KeyPair, ML_DSA_44_SIGNING, ML_DSA_65_SIGNING,
    ML_DSA_87_SIGNING, PqdsaKeyPair, PqdsaSigningAlgorithm,
};
use minicbor::Encoder;
use minicbor::encode;

use crate::crypto::{random, random_array, sha256};
use crate::model::{Algorithm, Passkey};
use crate::secret::SecretBytes;
use crate::{Error, Result};

const MAX_USER_HANDLE: usize = 64;
/// The longest name that a website can have.
const MAX_RP_ID: usize = 253;
/// Names are only shown to people. The specification allows cutting them after 64 bytes or more.
const MAX_NAME: usize = 256;
const CREDENTIAL_ID_SIZE: usize = 32;
const SEED_SIZE: usize = 32;

/// The person agreed.
const USER_PRESENT: u8 = 1 << 0;
/// The person was checked just now, such as with a fingerprint or the master password.
const USER_VERIFIED: u8 = 1 << 2;
/// Backup eligible: this passkey can get to another computer. That is true of all our passkeys,
/// because people can move them, and the specification counts moving by hand. It is a promise for
/// the whole life of a passkey, and websites refuse one that changes it.
///
/// We never set the flag for "backed up right now" (bit 4). Websites take that one to mean that
/// losing this computer doesn't lose the passkey, and may stop offering other ways to sign in.
/// Our backups are on the same computer, and we can't know if there is a copy anywhere else.
const BACKUP_ELIGIBLE: u8 = 1 << 3;
/// The new public key is included.
const HAS_CREDENTIAL: u8 = 1 << 6;

/// What a website asks for when it makes a passkey.
#[derive(Clone, Debug)]
pub struct Create {
    pub rp_id: String,
    pub rp_name: String,
    pub user_handle: Vec<u8>,
    pub user_name: String,
    pub user_display_name: String,
    /// The COSE numbers of the algorithms that the site accepts, the best one first.
    pub algorithms: Vec<i32>,
    /// Not used, because attestation "none" signs nothing.
    pub client_data_hash: [u8; 32],
    /// Whether the person was checked just now, and not only asked. The website relies on it.
    pub user_verified: bool,
}

#[derive(Clone, Debug)]
pub struct Created {
    /// What to store.
    pub passkey: Passkey,
    pub credential_id: Vec<u8>,
    pub attestation_object: Vec<u8>,
    pub authenticator_data: Vec<u8>,
    /// The public key as a COSE key, which is also inside `authenticator_data`.
    pub public_key_cose: Vec<u8>,
    /// The public key as SubjectPublicKeyInfo in DER, for `getPublicKey()`.
    pub public_key_der: Vec<u8>,
}

#[derive(Clone, Debug)]
pub struct Assertion {
    pub authenticator_data: Vec<u8>,
    pub signature: Vec<u8>,
    pub user_handle: Vec<u8>,
}

/// Whether [`create`] can do this, to find out before the person is asked. Returns the algorithm
/// to use: one that is safe from quantum computers if the site accepts it.
pub fn check(request: &Create) -> Result<Algorithm> {
    if request.rp_id.is_empty() || request.rp_id.len() > MAX_RP_ID {
        return Err(Error::Refused("the website's name has a wrong length"));
    }
    if request.user_handle.is_empty() || request.user_handle.len() > MAX_USER_HANDLE {
        return Err(Error::Refused("the user handle has a wrong length"));
    }
    choose(&request.algorithms).ok_or(Error::Unsupported(
        "any kind of passkey that this website accepts",
    ))
}

/// Makes a passkey.
pub fn create(request: &Create) -> Result<Created> {
    let algorithm = check(request)?;
    let new = NewKey::generate(algorithm).map_err(|_| Error::Unsupported("making a passkey"))?;
    let credential_id: [u8; CREDENTIAL_ID_SIZE] = random_array();

    let mut data = authenticator_data(&request.rp_id, request.user_verified, HAS_CREDENTIAL);
    // The kind of authenticator (AAGUID). Zeros say that we don't tell.
    data.extend_from_slice(&[0; 16]);
    data.extend_from_slice(&(CREDENTIAL_ID_SIZE as u16).to_be_bytes());
    data.extend_from_slice(&credential_id);
    data.extend_from_slice(&new.public_cose);

    Ok(Created {
        passkey: Passkey {
            rp_id: request.rp_id.clone(),
            rp_name: shorten(&request.rp_name),
            user_handle: request.user_handle.clone(),
            user_name: shorten(&request.user_name),
            user_display_name: shorten(&request.user_display_name),
            credential_id: credential_id.to_vec(),
            algorithm,
            private_key: new.private,
        },
        credential_id: credential_id.to_vec(),
        attestation_object: attestation_object(&data),
        authenticator_data: data,
        public_key_cose: new.public_cose,
        public_key_der: new.public_der,
    })
}

/// Signs in to `rp_id`. `user_verified` says whether the person was checked just now.
pub fn sign(
    passkey: &Passkey,
    rp_id: &str,
    client_data_hash: &[u8; 32],
    user_verified: bool,
) -> Result<Assertion> {
    if passkey.rp_id != rp_id {
        return Err(Error::Refused("the passkey belongs to another website"));
    }
    let authenticator_data = authenticator_data(rp_id, user_verified, 0);
    let message = [authenticator_data.as_slice(), client_data_hash].concat();
    Ok(Assertion {
        signature: signature(passkey, &message)?,
        authenticator_data,
        user_handle: passkey.user_handle.clone(),
    })
}

/// Whether the site already has one of these passkeys, so that it doesn't want another. `existing`
/// are the credential ids of the passkeys for the same site.
pub fn is_excluded(existing: &[&[u8]], excluded: &[Vec<u8>]) -> bool {
    excluded.iter().any(|id| existing.contains(&id.as_slice()))
}

fn choose(accepted: &[i32]) -> Option<Algorithm> {
    let known = || accepted.iter().filter_map(|&number| from_cose(number));
    known()
        .find(|algorithm| algorithm.is_quantum_safe())
        .or_else(|| known().next())
}

/// The numbers are in RFC 9964 (ML-DSA) and RFC 9053 (ES256).
fn cose_number(algorithm: Algorithm) -> i32 {
    match algorithm {
        Algorithm::MlDsa44 => -48,
        Algorithm::MlDsa65 => -49,
        Algorithm::MlDsa87 => -50,
        Algorithm::Es256 => -7,
    }
}

fn from_cose(number: i32) -> Option<Algorithm> {
    [
        Algorithm::MlDsa44,
        Algorithm::MlDsa65,
        Algorithm::MlDsa87,
        Algorithm::Es256,
    ]
    .into_iter()
    .find(|&algorithm| cose_number(algorithm) == number)
}

fn ml_dsa(algorithm: Algorithm) -> Option<&'static PqdsaSigningAlgorithm> {
    match algorithm {
        Algorithm::MlDsa44 => Some(&ML_DSA_44_SIGNING),
        Algorithm::MlDsa65 => Some(&ML_DSA_65_SIGNING),
        Algorithm::MlDsa87 => Some(&ML_DSA_87_SIGNING),
        Algorithm::Es256 => None,
    }
}

// aws-lc wipes all memory that it frees, and its key pairs and PKCS#8 documents with it, so the
// only copy of a private key that stays is the one in `SecretBytes`.
struct NewKey {
    private: SecretBytes,
    public_cose: Vec<u8>,
    public_der: Vec<u8>,
}

impl NewKey {
    fn generate(algorithm: Algorithm) -> std::result::Result<Self, Unspecified> {
        let number = cose_number(algorithm);
        if let Some(ml_dsa) = ml_dsa(algorithm) {
            let mut seed = vec![0; SEED_SIZE];
            random(&mut seed);
            let private = SecretBytes::new(seed);
            let pair =
                PqdsaKeyPair::from_seed(ml_dsa, private.reveal()).map_err(|_| Unspecified)?;
            Ok(Self {
                private,
                public_cose: ml_dsa_cose(number, pair.public_key().as_ref()),
                public_der: pair.public_key().as_der()?.as_ref().to_vec(),
            })
        } else {
            let pair = EcdsaKeyPair::generate(&ECDSA_P256_SHA256_ASN1_SIGNING)?;
            Ok(Self {
                private: SecretBytes::from(pair.to_pkcs8v1()?.as_ref()),
                public_cose: es256_cose(number, pair.public_key().as_ref())?,
                public_der: pair.public_key().as_der()?.as_ref().to_vec(),
            })
        }
    }
}

fn signature(passkey: &Passkey, message: &[u8]) -> Result<Vec<u8>> {
    let private = passkey.private_key.reveal();
    let failed = |_: Unspecified| Error::Unsupported("signing with this passkey");
    if let Some(ml_dsa) = ml_dsa(passkey.algorithm) {
        let pair = PqdsaKeyPair::from_seed(ml_dsa, private)
            .map_err(|_| Error::Damaged("the passkey's private key"))?;
        let mut signature = vec![0; ml_dsa.signature_len()];
        let size = pair.sign(message, &mut signature).map_err(failed)?;
        signature.truncate(size);
        Ok(signature)
    } else {
        let pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, private)
            .map_err(|_| Error::Damaged("the passkey's private key"))?;
        let signature = pair.sign(&SystemRandom::new(), message).map_err(failed)?;
        Ok(signature.as_ref().to_vec())
    }
}

fn authenticator_data(rp_id: &str, user_verified: bool, more_flags: u8) -> Vec<u8> {
    let mut flags = USER_PRESENT | BACKUP_ELIGIBLE | more_flags;
    if user_verified {
        flags |= USER_VERIFIED;
    }
    let mut data = sha256(rp_id.as_bytes()).to_vec();
    data.push(flags);
    // The signature counter. Copies of a passkey can't count together, so it stays zero, which
    // tells the website not to look at it.
    data.extend_from_slice(&[0; 4]);
    data
}

/// The keys of every map are in the order of CTAP2's canonical CBOR: positive numbers, then
/// negative ones, and short text before long text.
fn cbor(
    write: impl FnOnce(&mut Encoder<Vec<u8>>) -> std::result::Result<(), encode::Error<Infallible>>,
) -> Vec<u8> {
    let mut encoder = Encoder::new(Vec::new());
    write(&mut encoder).expect("writing to memory works");
    encoder.into_writer()
}

fn attestation_object(authenticator_data: &[u8]) -> Vec<u8> {
    cbor(|cbor| {
        cbor.map(3)?.str("fmt")?.str("none")?;
        cbor.str("attStmt")?.map(0)?;
        cbor.str("authData")?.bytes(authenticator_data)?.ok()
    })
}

/// Key type 7 is a key that belongs to one algorithm (AKP), and -1 is its public key.
fn ml_dsa_cose(number: i32, public: &[u8]) -> Vec<u8> {
    cbor(|cbor| {
        cbor.map(3)?.i8(1)?.i8(7)?;
        cbor.i8(3)?.i32(number)?;
        cbor.i8(-1)?.bytes(public)?.ok()
    })
}

/// Key type 2 is an elliptic curve: -1 is the curve (1 for P-256), and -2 and -3 are x and y.
fn es256_cose(number: i32, point: &[u8]) -> std::result::Result<Vec<u8>, Unspecified> {
    let [4, coordinates @ ..] = point else {
        return Err(Unspecified);
    };
    let (x, y) = coordinates.split_at_checked(32).ok_or(Unspecified)?;
    Ok(cbor(|cbor| {
        cbor.map(5)?.i8(1)?.i8(2)?;
        cbor.i8(3)?.i32(number)?;
        cbor.i8(-1)?.i8(1)?;
        cbor.i8(-2)?.bytes(x)?;
        cbor.i8(-3)?.bytes(y)?.ok()
    }))
}

fn shorten(name: &str) -> String {
    name.char_indices()
        .take_while(|(start, letter)| start + letter.len_utf8() <= MAX_NAME)
        .map(|(_, letter)| letter)
        .collect()
}

#[cfg(test)]
mod tests {
    use aws_lc_rs::signature::{
        ECDSA_P256_SHA256_ASN1, ML_DSA_44, ML_DSA_65, ML_DSA_87, UnparsedPublicKey,
        VerificationAlgorithm,
    };
    use minicbor::Decoder;
    use proptest::prelude::*;

    use super::*;

    const HASH: [u8; 32] = [9; 32];
    const ALL: [Algorithm; 4] = [
        Algorithm::MlDsa44,
        Algorithm::MlDsa65,
        Algorithm::MlDsa87,
        Algorithm::Es256,
    ];

    fn request(algorithms: &[i32]) -> Create {
        Create {
            rp_id: "example.com".into(),
            rp_name: "Example".into(),
            user_handle: vec![1, 2, 3],
            user_name: "sam".into(),
            user_display_name: "Sam".into(),
            algorithms: algorithms.to_vec(),
            client_data_hash: HASH,
            user_verified: true,
        }
    }

    fn make(algorithm: Algorithm) -> Created {
        create(&request(&[cose_number(algorithm)])).unwrap()
    }

    /// Reads an attestation object like a website does. Returns the authenticator data, the
    /// credential id, the algorithm's number and the public key in the form for verifying.
    fn read(attestation_object: &[u8]) -> (Vec<u8>, Vec<u8>, i32, Vec<u8>) {
        let mut cbor = Decoder::new(attestation_object);
        assert_eq!(cbor.map().unwrap(), Some(3));
        assert_eq!(cbor.str().unwrap(), "fmt");
        assert_eq!(cbor.str().unwrap(), "none");
        assert_eq!(cbor.str().unwrap(), "attStmt");
        assert_eq!(cbor.map().unwrap(), Some(0));
        assert_eq!(cbor.str().unwrap(), "authData");
        let data = cbor.bytes().unwrap();
        assert_eq!(cbor.position(), attestation_object.len());

        assert_eq!(data[..32], sha256(b"example.com"));
        assert_eq!(data[33..37], [0; 4], "signature counter");
        assert_eq!(data[37..53], [0; 16], "AAGUID");
        let id_size = usize::from(u16::from_be_bytes([data[53], data[54]]));
        let (id, cose) = data[55..].split_at(id_size);

        let mut cbor = Decoder::new(cose);
        let entries = cbor.map().unwrap();
        assert_eq!(cbor.i32().unwrap(), 1);
        let key_type = cbor.i32().unwrap();
        assert_eq!(cbor.i32().unwrap(), 3);
        let number = cbor.i32().unwrap();
        assert_eq!(cbor.i32().unwrap(), -1);
        let public = if key_type == 7 {
            assert_eq!(entries, Some(3));
            cbor.bytes().unwrap().to_vec()
        } else {
            assert_eq!((entries, key_type), (Some(5), 2));
            assert_eq!(cbor.i32().unwrap(), 1, "curve");
            assert_eq!(cbor.i32().unwrap(), -2);
            let x = cbor.bytes().unwrap();
            assert_eq!(cbor.i32().unwrap(), -3);
            [&[4], x, cbor.bytes().unwrap()].concat()
        };
        assert_eq!(cbor.position(), cose.len());
        (data.to_vec(), id.to_vec(), number, public)
    }

    fn verifier(number: i32) -> &'static dyn VerificationAlgorithm {
        match number {
            -48 => &ML_DSA_44,
            -49 => &ML_DSA_65,
            -50 => &ML_DSA_87,
            -7 => &ECDSA_P256_SHA256_ASN1,
            _ => panic!("unknown algorithm"),
        }
    }

    #[test]
    fn websites_can_verify_signatures() {
        for algorithm in ALL {
            let created = make(algorithm);
            let (data, id, number, public) = read(&created.attestation_object);
            assert_eq!(data, created.authenticator_data);
            assert_eq!(id, created.credential_id);
            assert_eq!(id, created.passkey.credential_id);
            assert_eq!(id.len(), 32);
            assert_eq!(number, cose_number(algorithm));
            assert!(data.ends_with(&created.public_key_cose));

            let assertion = sign(&created.passkey, "example.com", &HASH, true).unwrap();
            assert_eq!(assertion.user_handle, [1, 2, 3]);
            let mut message = [&assertion.authenticator_data[..], &HASH].concat();
            // The verifier takes both forms of a public key.
            for public in [&public, &created.public_key_der] {
                let public = UnparsedPublicKey::new(verifier(number), public);
                public.verify(&message, &assertion.signature).unwrap();
            }
            message[32] ^= USER_VERIFIED;
            let public = UnparsedPublicKey::new(verifier(number), &public);
            assert!(public.verify(&message, &assertion.signature).is_err());
        }
    }

    #[test]
    fn flags_are_exact() {
        for (user_verified, when_created, when_signing) in [
            (true, 0b0100_1101, 0b0000_1101),
            (false, 0b0100_1001, 0b0000_1001),
        ] {
            let created = create(&Create {
                user_verified,
                ..request(&[-7])
            })
            .unwrap();
            assert_eq!(created.authenticator_data[32], when_created);
            let assertion = sign(&created.passkey, "example.com", &HASH, user_verified).unwrap();
            let expected = [&sha256(b"example.com")[..], &[when_signing, 0, 0, 0, 0]].concat();
            assert_eq!(assertion.authenticator_data, expected);
        }
    }

    #[test]
    fn quantum_safe_algorithms_come_first() {
        assert_eq!(choose(&[-7, -257, -49, -48]), Some(Algorithm::MlDsa65));
        assert_eq!(choose(&[-50, -48, -7]), Some(Algorithm::MlDsa87));
        assert_eq!(choose(&[-48]), Some(Algorithm::MlDsa44));
        assert_eq!(choose(&[-257, -8, -7]), Some(Algorithm::Es256));
        for unknown in [&[][..], &[-257, -8, 0, 48, 7, i32::MIN, i32::MAX]] {
            assert!(matches!(
                create(&request(unknown)),
                Err(Error::Unsupported(_))
            ));
        }
    }

    #[test]
    fn other_websites_are_refused() {
        let passkey = make(Algorithm::Es256).passkey;
        for other in [
            "",
            "com",
            "example.com.",
            "Example.com",
            "login.example.com",
            "example.com.evil.net",
        ] {
            assert!(matches!(
                sign(&passkey, other, &HASH, true),
                Err(Error::Refused(_))
            ));
        }
    }

    #[test]
    fn cbor_is_canonical() {
        for (algorithm, start) in [
            (Algorithm::MlDsa44, "a3010703382f20590520"),
            (Algorithm::MlDsa65, "a30107033830205907a0"),
            (Algorithm::MlDsa87, "a3010703383120590a20"),
            (Algorithm::Es256, "a5010203262001215820"),
        ] {
            let created = make(algorithm);
            let cose = &created.public_key_cose;
            let hex: String = cose[..10]
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect();
            assert_eq!(hex, start);
            if algorithm == Algorithm::Es256 {
                assert_eq!(
                    (cose[42..45].to_vec(), cose.len()),
                    (vec![0x22, 0x58, 32], 77)
                );
            }

            let data = &created.authenticator_data;
            let mut expected = b"\xa3\x63fmt\x64none\x67attStmt\xa0\x68authData".to_vec();
            match u8::try_from(data.len()) {
                Ok(size) => expected.extend([0x58, size]),
                Err(_) => {
                    expected.push(0x59);
                    expected.extend((data.len() as u16).to_be_bytes());
                }
            }
            expected.extend(data);
            assert_eq!(created.attestation_object, expected);
        }
    }

    #[test]
    fn stored_passkeys_still_sign() {
        for algorithm in ALL {
            let created = make(algorithm);
            let stored = postcard::to_allocvec(&created.passkey).unwrap();
            let passkey: Passkey = postcard::from_bytes(&stored).unwrap();
            assert_eq!(passkey, created.passkey);
            let assertion = sign(&passkey, "example.com", &HASH, false).unwrap();
            let (_, _, number, public) = read(&created.attestation_object);
            UnparsedPublicKey::new(verifier(number), public)
                .verify(
                    &[&assertion.authenticator_data[..], &HASH].concat(),
                    &assertion.signature,
                )
                .unwrap();
        }
    }

    #[test]
    fn sizes_are_checked() {
        let with_handle = |size| {
            create(&Create {
                user_handle: vec![7; size],
                ..request(&[-7])
            })
        };
        assert!(with_handle(1).is_ok());
        assert!(with_handle(64).is_ok());
        for size in [0, 65, 100_000] {
            assert!(matches!(with_handle(size), Err(Error::Refused(_))));
        }
        for rp_id in [String::new(), "a".repeat(254)] {
            let request = Create {
                rp_id,
                ..request(&[-7])
            };
            assert!(matches!(create(&request), Err(Error::Refused(_))));
        }
    }

    #[test]
    fn long_names_are_cut_between_letters() {
        let created = create(&Create {
            rp_name: String::new(),
            user_name: "a".repeat(100_000),
            // Three bytes each, so the limit falls inside a letter.
            user_display_name: "€".repeat(100_000),
            ..request(&[-7])
        })
        .unwrap();
        assert_eq!(created.passkey.rp_name, "");
        assert_eq!(created.passkey.user_name, "a".repeat(256));
        assert_eq!(created.passkey.user_display_name, "€".repeat(85));
    }

    #[test]
    fn damaged_private_keys_are_reported() {
        for algorithm in ALL {
            let mut passkey = make(algorithm).passkey;
            let private = passkey.private_key.reveal().to_vec();
            for damaged in [&[][..], &private[1..], &private[..private.len() - 1]] {
                passkey.private_key = SecretBytes::from(damaged);
                assert!(matches!(
                    sign(&passkey, "example.com", &HASH, true),
                    Err(Error::Damaged(_))
                ));
            }
        }
    }

    #[test]
    fn passkeys_are_never_the_same() {
        for algorithm in ALL {
            let (one, two) = (make(algorithm), make(algorithm));
            assert_ne!(one.credential_id, two.credential_id);
            assert_ne!(one.public_key_cose, two.public_key_cose);
            assert!(one.passkey.private_key != two.passkey.private_key);
        }
    }

    #[test]
    fn finds_excluded_passkeys() {
        let existing: [&[u8]; 2] = [&[1, 2], &[3]];
        assert!(is_excluded(&existing, &[vec![9], vec![3]]));
        assert!(!is_excluded(&existing, &[vec![1], vec![], vec![1, 2, 3]]));
        assert!(!is_excluded(&existing, &[]));
        assert!(!is_excluded(&[], &[vec![1, 2]]));
    }

    proptest! {
        #[test]
        fn hostile_requests_never_panic(
            rp_id in "\\PC{0,300}",
            name in ".{0,300}",
            user_handle in prop::collection::vec(any::<u8>(), 0..80),
            algorithms in prop::collection::vec(prop_oneof![-51..=-6, any::<i32>()], 0..20),
            user_verified: bool,
        ) {
            let request = Create {
                rp_id: rp_id.clone(),
                rp_name: name.clone(),
                user_handle,
                user_name: name.clone(),
                user_display_name: name,
                algorithms,
                client_data_hash: HASH,
                user_verified,
            };
            if let Ok(created) = create(&request) {
                prop_assert!(sign(&created.passkey, &rp_id, &HASH, user_verified).is_ok());
            }
        }

        #[test]
        fn hostile_private_keys_never_panic(
            private in prop::collection::vec(any::<u8>(), 0..200),
            which in 0..ALL.len(),
        ) {
            let mut passkey = Passkey {
                rp_id: "example.com".into(),
                rp_name: String::new(),
                user_handle: Vec::new(),
                user_name: String::new(),
                user_display_name: String::new(),
                credential_id: Vec::new(),
                algorithm: ALL[which],
                private_key: SecretBytes::from(&private[..]),
            };
            let _ = sign(&passkey, "example.com", &HASH, true);
            passkey.private_key = SecretBytes::new(private.into_iter().take(SEED_SIZE).collect());
            let _ = sign(&passkey, "example.com", &HASH, true);
        }
    }
}
