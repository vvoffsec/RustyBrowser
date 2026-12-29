//! Saved sign-ins: the cookies that keep the person signed in, by website.
//!
//! | Part             | Size |                                                      |
//! |------------------|------|------------------------------------------------------|
//! | magic, version   | 8    |                                                      |
//! | key check        | 28   | nothing, encrypted by the `sign_ins` key             |
//! | number of sites  | 4    | little-endian                                        |
//! | for each site    |      | sorted by name                                       |
//! | - name           | 32   | a keyed hash, with a key from the device secret      |
//! | - domain         | 60   | a keyed hash too, encrypted by the `sign_ins` key    |
//! | - size           | 4    | little-endian                                        |
//! | - cookies        |      | encrypted by the `sign_ins` key, with both of the    |
//! |                  |      | above bound                                          |
//!
//! The names can be checked with the device secret alone, so [`Hints`] knows whether an unlock is
//! worth offering while the vault is locked. They are part of this file, and not in one of their
//! own, so that the two can't disagree. Without the device secret they say nothing.
//!
//! The registrable domain is there because addresses below one cost its owner nothing, so each
//! domain gets only a small part of the space. It's encrypted once more, or anyone could see which
//! addresses belong together.
//!
//! Someone who can write files could put back an older copy of one site's cookies, or take them
//! away. That would be noticed only with a key in hand, which `remove` and `clear` don't have,
//! and it gives them nothing: the cookies stay unreadable, and belong to the same site.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::crypto::{self, OVERHEAD};
use crate::secret::{Key, SecretBytes};
use crate::sites::{self, Page};
use crate::store::{MOST_IN_FILE, size_field, take, take_array};
use crate::{Error, Result, files};

const MAGIC: &[u8; 8] = b"RBSIGNS\x02";
const MOST_PER_SITE: usize = 1024 * 1024;
const MOST_SITES: usize = 10_000;
/// The limits for all addresses of one registrable domain together.
const MOST_PER_DOMAIN: usize = 2 * 1024 * 1024;
const MOST_SITES_PER_DOMAIN: usize = 200;
/// Sizes are rounded up to a multiple of this, because they could give away the website.
const STEP: usize = 1024;

const KEY_CHECK: &[u8] = b"rustybrowser sign-ins: key check";
const DOMAIN: &[u8] = b"rustybrowser sign-ins: domain\0";
const COOKIES: &[u8] = b"rustybrowser sign-ins: cookies\0";

type Name = [u8; 32];
type SealedDomain = [u8; 32 + OVERHEAD];

fn name_key(device: &Key) -> Key {
    device.derive("rustybrowser sign-ins: names")
}

fn hash(text: &str, name_key: &Key) -> Name {
    let hash = name_key.derive(text);
    let mut bytes = [0; 32];
    bytes.copy_from_slice(hash.bytes());
    bytes
}

fn name(site: &str, name_key: &Key) -> Name {
    hash(&format!("site {site}"), name_key)
}

fn domain(site: &str, name_key: &Key) -> Result<Name> {
    let page = Page::of_site(site)?;
    Ok(hash(&format!("domain {}", sites::site(&page)), name_key))
}

/// What is saved for one site.
#[derive(Clone)]
struct Saved {
    /// Nothing if it's damaged. Then the cookies can't be read either.
    domain: Option<Name>,
    sealed_domain: SealedDomain,
    cookies: Vec<u8>,
}

impl Saved {
    fn seal(key: &Key, name: &Name, domain: Name, cookies: &[u8]) -> Self {
        let sealed_domain: SealedDomain = (crypto::seal(key, &[DOMAIN, name].concat(), &domain)
            .try_into())
        .expect("a hash has a fixed size");
        let context = [COOKIES, name, &sealed_domain].concat();
        Self {
            domain: Some(domain),
            sealed_domain,
            cookies: crypto::seal_padded(key, &context, cookies, STEP),
        }
    }

    fn read(key: &Key, name: &Name, (sealed_domain, cookies): (SealedDomain, &[u8])) -> Self {
        let domain = crypto::open(key, &[DOMAIN, name].concat(), &sealed_domain);
        Self {
            domain: domain.ok().and_then(|hash| hash.reveal().try_into().ok()),
            sealed_domain,
            cookies: cookies.to_vec(),
        }
    }

    fn open(&self, key: &Key, name: &Name) -> Result<SecretBytes> {
        let context = [COOKIES, name, &self.sealed_domain].concat();
        crypto::open_padded(key, &context, &self.cookies)
            .map_err(|_| Error::Damaged("the sign-in of a website"))
    }
}

/// The sign-ins of an unlocked vault. The cookies stay encrypted in memory. Changes are on the
/// disk before a call returns, and nothing changes if it fails. It refuses to write if anything
/// else changed the file. Then open it again.
pub struct SignIns {
    path: PathBuf,
    name_key: Key,
    key_check: [u8; OVERHEAD],
    sites: BTreeMap<Name, Saved>,
    /// The hash of the file as this last saw it, or nothing if there was none.
    on_disk: Option<[u8; 32]>,
}

impl SignIns {
    /// A missing file means that there are none.
    ///
    /// Fails with [`Error::WrongKey`] if the file belongs to another key: see
    /// [`SignIns::change_key`].
    pub fn open(path: &Path, key: &Key, device: &Key) -> Result<Self> {
        let (key_check, sites, on_disk) = match files::read(path, MOST_IN_FILE as u64) {
            Ok(file) => {
                let (key_check, sites) = parse(&file)?;
                crypto::open(key, KEY_CHECK, &key_check)?;
                let sites =
                    (sites.into_iter()).map(|(name, parts)| (name, Saved::read(key, &name, parts)));
                (key_check, sites.collect(), Some(crypto::sha256(&file)))
            }
            Err(Error::NotFound) => (new_key_check(key), BTreeMap::new(), None),
            Err(error) => return Err(error),
        };
        Ok(Self {
            path: path.to_owned(),
            name_key: name_key(device),
            key_check,
            sites,
            on_disk,
        })
    }

    pub fn get(&self, site: &str, key: &Key) -> Result<Option<SecretBytes>> {
        let name = name(site, &self.name_key);
        (self.sites.get(&name))
            .map(|saved| saved.open(key, &name))
            .transpose()
    }

    /// `site` has to be an origin such as `https://example.com`.
    pub fn put(&mut self, site: &str, cookies: &[u8], key: &Key) -> Result<()> {
        let mut sites = self.sites.clone();
        self.add(&mut sites, site, cookies, key)?;
        self.save(self.key_check, sites)
    }

    /// Saves several, and writes the file only once. Returns the ones that were refused, which
    /// doesn't stop the others.
    pub fn put_all(
        &mut self,
        all: impl Iterator<Item = (String, SecretBytes)>,
        key: &Key,
    ) -> Result<Vec<String>> {
        let mut sites = self.sites.clone();
        let mut refused = Vec::new();
        for (site, cookies) in all {
            match self.add(&mut sites, &site, cookies.reveal(), key) {
                Err(Error::Refused(_)) => refused.push(site),
                result => result?,
            }
        }
        self.save(self.key_check, sites)?;
        Ok(refused)
    }

    /// Adds one to `sites`, unless that would be too much.
    fn add(
        &self,
        sites: &mut BTreeMap<Name, Saved>,
        site: &str,
        cookies: &[u8],
        key: &Key,
    ) -> Result<()> {
        // Otherwise they could never be read again.
        crypto::open(key, KEY_CHECK, &self.key_check)?;
        if cookies.len() > MOST_PER_SITE {
            return Err(Error::Refused("this website has too many cookies"));
        }
        let domain = domain(site, &self.name_key)?;
        let name = name(site, &self.name_key);
        if sites.len() >= MOST_SITES && !sites.contains_key(&name) {
            return Err(Error::Refused("there are too many saved sign-ins"));
        }
        let new = Saved::seal(key, &name, domain, cookies);
        let others = || sites.iter().filter(|(other, _)| **other != name);
        let of_domain = others().filter(|(_, saved)| saved.domain == Some(domain));
        let (count, size) = of_domain.fold((0, 0), |(count, size), (_, saved)| {
            (count + 1, size + saved.cookies.len())
        });
        if count >= MOST_SITES_PER_DOMAIN || size + new.cookies.len() > MOST_PER_DOMAIN {
            return Err(Error::Refused("this domain has too many saved sign-ins"));
        }
        let all = others().map(|(_, saved)| saved).chain([&new]);
        if file_size(all) > MOST_IN_FILE {
            return Err(Error::Refused("the saved sign-ins take up too much space"));
        }
        sites.insert(name, new);
        Ok(())
    }

    /// It's fine if there is nothing to remove.
    pub fn remove(&mut self, site: &str) -> Result<()> {
        let mut sites = self.sites.clone();
        match sites.remove(&name(site, &self.name_key)) {
            Some(_) => self.save(self.key_check, sites),
            None => Ok(()),
        }
    }

    pub fn clear(&mut self) -> Result<()> {
        self.save(self.key_check, BTreeMap::new())
    }

    /// Encrypts everything again, after [`crate::store::change_password`] replaced the root key.
    ///
    /// Open the sign-ins with the old key first, then change the password, then call this. If it
    /// fails, it can be tried again while the old key is in memory. After a crash in between, the
    /// old key is gone for good, and `open` fails with [`Error::WrongKey`]. Then delete the file:
    /// the person has to sign in to websites again, and loses nothing else. Keeping the old key
    /// somewhere for this rare case would defeat the reason for replacing it.
    ///
    /// Cookies that are damaged are left out, so that they don't stand in the way of the others.
    pub fn change_key(&mut self, old: &Key, new: &Key) -> Result<()> {
        crypto::open(old, KEY_CHECK, &self.key_check)?;
        let sites = (self.sites.iter())
            .filter_map(|(name, saved)| {
                let cookies = saved.open(old, name).ok()?;
                let saved = Saved::seal(new, name, saved.domain?, cookies.reveal());
                Some((*name, saved))
            })
            .collect();
        self.save(new_key_check(new), sites)
    }

    fn save(&mut self, key_check: [u8; OVERHEAD], sites: BTreeMap<Name, Saved>) -> Result<()> {
        let mut file = Vec::with_capacity(file_size(sites.values()));
        file.extend_from_slice(MAGIC);
        file.extend_from_slice(&key_check);
        file.extend_from_slice(&(sites.len() as u32).to_le_bytes());
        for (name, saved) in &sites {
            file.extend_from_slice(name);
            file.extend_from_slice(&saved.sealed_domain);
            file.extend_from_slice(&size_field(&saved.cookies)?.to_le_bytes());
            file.extend_from_slice(&saved.cookies);
        }
        // Otherwise this could bring back an old key, and with it lose all sign-ins.
        let found = match files::read(&self.path, MOST_IN_FILE as u64) {
            Err(Error::NotFound) => None,
            result => Some(crypto::sha256(&result?)),
        };
        if found != self.on_disk {
            return Err(Error::Refused(
                "the saved sign-ins have changed, so open them again",
            ));
        }
        files::replace(&self.path, &file)?;
        self.key_check = key_check;
        self.sites = sites;
        self.on_disk = Some(crypto::sha256(&file));
        Ok(())
    }
}

/// Knows which websites may have a saved sign-in, for a locked vault. Read it again after each
/// time that the vault was unlocked.
pub struct Hints(BTreeSet<Name>);

impl Hints {
    /// Empty if the file is missing or damaged, because then an unlock wouldn't help.
    pub fn read(path: &Path) -> Self {
        let file = files::read(path, MOST_IN_FILE as u64).unwrap_or_default();
        Self(parse(&file).map_or_else(
            |_| BTreeSet::new(),
            |(_, sites)| sites.into_keys().collect(),
        ))
    }

    pub fn might_have(&self, site: &str, device: &Key) -> bool {
        self.0.contains(&name(site, &name_key(device)))
    }
}

fn file_size<'a>(sites: impl Iterator<Item = &'a Saved>) -> usize {
    let sizes = sites.map(|saved| 32 + saved.sealed_domain.len() + 4 + saved.cookies.len());
    MAGIC.len() + OVERHEAD + 4 + sizes.sum::<usize>()
}

fn new_key_check(key: &Key) -> [u8; OVERHEAD] {
    (crypto::seal(key, KEY_CHECK, &[]).try_into()).expect("nothing has a fixed size")
}

/// The key check, and the encrypted domain and cookies by name.
type Parts<'a> = ([u8; OVERHEAD], BTreeMap<Name, (SealedDomain, &'a [u8])>);

fn parse(mut file: &[u8]) -> Result<Parts<'_>> {
    if take_array(&mut file)? != *MAGIC {
        return Err(Error::Damaged("this isn't a file with sign-ins"));
    }
    let key_check = take_array(&mut file)?;
    let count = u32::from_le_bytes(take_array(&mut file)?);
    if count as usize > MOST_SITES {
        return Err(Error::Damaged("there are too many saved sign-ins"));
    }
    let mut sites = BTreeMap::new();
    for _ in 0..count {
        let name: Name = take_array(&mut file)?;
        let domain = take_array(&mut file)?;
        let size = u32::from_le_bytes(take_array(&mut file)?);
        // Only one order is right, which rules out repeated names too.
        if sites
            .last_key_value()
            .is_some_and(|(last, _)| *last >= name)
        {
            return Err(Error::Damaged("the saved sign-ins are out of order"));
        }
        sites.insert(name, (domain, take(&mut file, size as usize)?));
    }
    if !file.is_empty() {
        return Err(Error::Damaged("there is more than there should be"));
    }
    Ok((key_check, sites))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use proptest::prelude::*;
    use tempfile::TempDir;

    use super::*;

    struct Setup {
        _folder: TempDir,
        path: PathBuf,
        key: Key,
        device: Key,
    }

    impl Setup {
        fn new() -> Self {
            let _folder = tempfile::tempdir().unwrap();
            Self {
                path: _folder.path().join("sign-ins"),
                _folder,
                key: Key::random(),
                device: Key::random(),
            }
        }

        fn open(&self) -> Result<SignIns> {
            SignIns::open(&self.path, &self.key, &self.device)
        }

        fn might_have(&self, site: &str) -> bool {
            Hints::read(&self.path).might_have(site, &self.device)
        }
    }

    fn get(sign_ins: &SignIns, site: &str, key: &Key) -> Option<Vec<u8>> {
        let cookies = sign_ins.get(site, key).unwrap();
        cookies.map(|cookies| cookies.reveal().to_vec())
    }

    #[test]
    fn keeps_cookies_and_hints_in_step() {
        let setup = Setup::new();
        let key = &setup.key;
        let mut sign_ins = setup.open().unwrap();
        assert_eq!(get(&sign_ins, "https://a.example", key), None);
        assert!(!setup.might_have("https://a.example"));

        sign_ins.put("https://a.example", b"old", key).unwrap();
        sign_ins.put("https://a.example", b"one", key).unwrap();
        sign_ins.put("https://b.example", b"", key).unwrap();
        let mut sign_ins = setup.open().unwrap();
        assert_eq!(get(&sign_ins, "https://a.example", key).unwrap(), b"one");
        assert_eq!(get(&sign_ins, "https://b.example", key).unwrap(), b"");
        assert!(setup.might_have("https://a.example") && setup.might_have("https://b.example"));
        assert!(!setup.might_have("https://example"));
        // Without the device secret, the hints give nothing away.
        assert!(!Hints::read(&setup.path).might_have("https://a.example", &Key::random()));

        sign_ins.remove("https://a.example").unwrap();
        sign_ins.remove("https://a.example").unwrap();
        assert!(!setup.might_have("https://a.example") && setup.might_have("https://b.example"));
        sign_ins.clear().unwrap();
        assert!(!setup.might_have("https://b.example"));
        assert!(setup.open().unwrap().sites.is_empty());
    }

    #[test]
    fn hides_websites_cookies_and_sizes() {
        let setup = Setup::new();
        let mut sign_ins = setup.open().unwrap();
        sign_ins
            .put("https://a.example", b"session=1", &setup.key)
            .unwrap();
        let file = fs::read(&setup.path).unwrap();
        for text in [&b"https://a.example"[..], b"session"] {
            assert!(!file.windows(text.len()).any(|part| part == text));
        }
        sign_ins
            .put("https://a.example", &[b'x'; 900], &setup.key)
            .unwrap();
        assert_eq!(fs::read(&setup.path).unwrap().len(), file.len());
    }

    #[test]
    fn cookies_belong_to_their_website() {
        let setup = Setup::new();
        let mut sign_ins = setup.open().unwrap();
        for site in ["https://a.example", "https://b.example"] {
            sign_ins.put(site, site.as_bytes(), &setup.key).unwrap();
        }
        let mut data: Vec<_> = sign_ins.sites.values().cloned().collect();
        data.reverse();
        let names = sign_ins.sites.keys().copied();
        let swapped = names.zip(data).collect();
        sign_ins.save(sign_ins.key_check, swapped).unwrap();
        for site in ["https://a.example", "https://b.example"] {
            let cookies = setup.open().unwrap().get(site, &setup.key);
            assert!(matches!(cookies, Err(Error::Damaged(_))));
        }
    }

    #[test]
    fn one_website_cannot_take_the_space_of_others() {
        let setup = Setup::new();
        let mut sign_ins = setup.open().unwrap();
        let mut stored = 0;
        for (size, addresses) in [(MOST_PER_SITE, 10), (0, 250)] {
            for number in 0..addresses {
                let site = format!("https://a{number}.{size}.evil.com");
                let cookies = vec![1; size];
                stored += usize::from(sign_ins.put(&site, &cookies, &setup.key).is_ok());
            }
        }
        assert!(stored <= MOST_SITES_PER_DOMAIN, "{stored} were stored");
        assert!(fs::metadata(&setup.path).unwrap().len() < 3 * 1024 * 1024);
        // Another one has all the space it may need.
        let large = vec![2; MOST_PER_SITE];
        sign_ins
            .put("https://a.example", &large, &setup.key)
            .unwrap();
        let mut sign_ins = setup.open().unwrap();
        assert_eq!(
            get(&sign_ins, "https://a.example", &setup.key).unwrap(),
            large
        );

        // The limit is still there after a restart, and with a new key.
        let one_more = |all: &mut SignIns, key| all.put("https://b.evil.com", b"", key);
        assert!(one_more(&mut sign_ins, &setup.key).is_err());
        let new = Key::random();
        sign_ins.change_key(&setup.key, &new).unwrap();
        assert!(one_more(&mut sign_ins, &new).is_err());
        sign_ins.remove("https://a0.0.evil.com").unwrap();
        one_more(&mut sign_ins, &new).unwrap();
    }

    #[test]
    fn a_full_file_does_not_stop_the_others() {
        let setup = Setup::new();
        let mut sign_ins = setup.open().unwrap();
        let large = SecretBytes::new(vec![1; MOST_PER_SITE]);
        // The file has room for 63 of these.
        let mut all: Vec<_> = (0..65)
            .map(|number| (format!("https://site{number}.com"), large.clone()))
            .collect();
        all.push(("https://a.example".into(), b"one"[..].into()));
        let refused = sign_ins.put_all(all.into_iter(), &setup.key).unwrap();
        assert_eq!(refused, ["https://site63.com", "https://site64.com"]);
        let sign_ins = setup.open().unwrap();
        assert_eq!(
            get(&sign_ins, "https://a.example", &setup.key).unwrap(),
            b"one"
        );
    }

    #[test]
    fn refuses_other_keys_and_too_much() {
        let setup = Setup::new();
        let mut sign_ins = setup.open().unwrap();
        let large = vec![0; MOST_PER_SITE];
        sign_ins
            .put("https://a.example", &large, &setup.key)
            .unwrap();
        assert_eq!(
            get(&sign_ins, "https://a.example", &setup.key).unwrap(),
            large
        );
        let too_large = sign_ins.put(
            "https://a.example",
            &[&large[..], b"x"].concat(),
            &setup.key,
        );
        assert!(matches!(too_large, Err(Error::Refused(_))));
        let other_key = sign_ins.put("https://a.example", b"", &Key::random());
        assert!(matches!(other_key, Err(Error::WrongKey)));
        let other_key = SignIns::open(&setup.path, &Key::random(), &setup.device);
        assert!(matches!(other_key, Err(Error::WrongKey)));

        let many = (0..MOST_SITES as u32).map(|number| {
            let mut name = [0; 32];
            name[..4].copy_from_slice(&number.to_be_bytes());
            (name, Saved::seal(&setup.key, &name, name, b""))
        });
        sign_ins.save(sign_ins.key_check, many.collect()).unwrap();
        let mut sign_ins = setup.open().unwrap();
        let one_more = sign_ins.put("https://a.example", b"", &setup.key);
        assert!(matches!(one_more, Err(Error::Refused(_))));
    }

    #[test]
    fn changes_the_key() {
        let setup = Setup::new();
        let new = Key::random();
        let mut sign_ins = setup.open().unwrap();
        sign_ins
            .put("https://a.example", b"one", &setup.key)
            .unwrap();
        assert!(sign_ins.change_key(&Key::random(), &new).is_err());
        assert_eq!(
            get(&sign_ins, "https://a.example", &setup.key).unwrap(),
            b"one"
        );
        // What a crash before the change leaves.
        let crashed = SignIns::open(&setup.path, &new, &setup.device);
        assert!(matches!(crashed, Err(Error::WrongKey)));

        sign_ins.change_key(&setup.key, &new).unwrap();
        assert_eq!(get(&sign_ins, "https://a.example", &new).unwrap(), b"one");
        assert!(matches!(setup.open(), Err(Error::WrongKey)));
        let sign_ins = SignIns::open(&setup.path, &new, &setup.device).unwrap();
        assert_eq!(get(&sign_ins, "https://a.example", &new).unwrap(), b"one");
        assert!(setup.might_have("https://a.example"));
    }

    #[test]
    fn old_sign_ins_never_overwrite_newer_ones() {
        let setup = Setup::new();
        let new = Key::random();
        let mut stale = setup.open().unwrap();
        let mut sign_ins = setup.open().unwrap();
        sign_ins
            .put("https://a.example", b"one", &setup.key)
            .unwrap();
        // The file didn't exist when this one was opened.
        let result = stale.put("https://b.example", b"", &setup.key);
        assert!(matches!(result, Err(Error::Refused(_))));

        let mut stale = setup.open().unwrap();
        sign_ins.change_key(&setup.key, &new).unwrap();
        for result in [
            stale.put("https://b.example", b"", &setup.key),
            stale.remove("https://a.example"),
            stale.clear(),
        ] {
            assert!(matches!(result, Err(Error::Refused(_))));
        }
        let mut sign_ins = SignIns::open(&setup.path, &new, &setup.device).unwrap();
        assert_eq!(get(&sign_ins, "https://a.example", &new).unwrap(), b"one");

        fs::remove_file(&setup.path).unwrap();
        assert!(matches!(sign_ins.clear(), Err(Error::Refused(_))));
    }

    #[test]
    fn failed_writes_change_nothing() {
        let setup = Setup::new();
        let mut sign_ins = setup.open().unwrap();
        sign_ins
            .put("https://a.example", b"one", &setup.key)
            .unwrap();
        let before = fs::read(&setup.path).unwrap();
        let _full = files::full_disk();
        assert!(
            sign_ins
                .put("https://a.example", b"two", &setup.key)
                .is_err()
        );
        assert!(sign_ins.remove("https://a.example").is_err());
        assert!(sign_ins.clear().is_err());
        assert!(sign_ins.change_key(&setup.key, &Key::random()).is_err());
        assert_eq!(
            get(&sign_ins, "https://a.example", &setup.key).unwrap(),
            b"one"
        );
        assert_eq!(fs::read(&setup.path).unwrap(), before);
    }

    #[test]
    fn a_damaged_file_never_gives_wrong_cookies() {
        let setup = Setup::new();
        let sites = ["https://a.example", "https://b.example"];
        let mut sign_ins = setup.open().unwrap();
        for site in sites {
            sign_ins.put(site, site.as_bytes(), &setup.key).unwrap();
        }
        let file = fs::read(&setup.path).unwrap();
        for place in 0..file.len() {
            let mut changed = file.clone();
            changed[place] ^= 1;
            fs::write(&setup.path, changed).unwrap();
            let Ok(sign_ins) = setup.open() else {
                continue;
            };
            let unharmed = sites.map(|site| match sign_ins.get(site, &setup.key) {
                Ok(Some(cookies)) => {
                    assert_eq!(cookies.reveal(), site.as_bytes());
                    true
                }
                _ => false,
            });
            // The other website isn't affected.
            assert_eq!(unharmed.iter().filter(|ok| **ok).count(), 1, "byte {place}");
        }
    }

    #[test]
    fn websites_come_in_one_order() {
        let setup = Setup::new();
        let mut sign_ins = setup.open().unwrap();
        for site in ["https://a.example", "https://b.example"] {
            sign_ins.put(site, b"one", &setup.key).unwrap();
        }
        let file = fs::read(&setup.path).unwrap();
        let (start, sites) = file.split_at(MAGIC.len() + OVERHEAD + 4);
        let (first, second) = sites.split_at(sites.len() / 2);
        for (sites, is_right) in [
            ([first, second], true),
            ([second, first], false),
            ([first, first], false),
        ] {
            fs::write(&setup.path, [start, sites[0], sites[1]].concat()).unwrap();
            assert_eq!(setup.open().is_ok(), is_right);
        }
    }

    #[test]
    fn notices_every_cut() {
        let setup = Setup::new();
        let mut sign_ins = setup.open().unwrap();
        for site in ["https://a.example", "https://b.example"] {
            sign_ins.put(site, b"one", &setup.key).unwrap();
        }
        let file = fs::read(&setup.path).unwrap();
        for size in 0..file.len() {
            assert!(parse(&file[..size]).is_err(), "{size} bytes");
        }
        fs::write(&setup.path, &file[..file.len() - 1]).unwrap();
        assert!(setup.open().is_err());
        assert!(!setup.might_have("https://a.example"));
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(300))]

        #[test]
        fn random_files_are_refused(
            data in prop::collection::vec(any::<u8>(), 0..300),
            count in 0..4_u32,
            start in 0..3,
        ) {
            let setup = Setup::new();
            let mut file = Vec::new();
            if start > 0 {
                file.extend_from_slice(MAGIC);
            }
            if start > 1 {
                file.extend_from_slice(&new_key_check(&setup.key));
                file.extend_from_slice(&count.to_le_bytes());
            }
            file.extend_from_slice(&data);
            fs::write(&setup.path, file).unwrap();
            let valid = start > 1 && count == 0 && data.is_empty();
            prop_assert_eq!(setup.open().is_ok(), valid);
            prop_assert!(!setup.might_have("https://a.example"));
        }
    }
}
