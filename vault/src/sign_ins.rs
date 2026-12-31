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
//! The names can be checked with the device secret alone, so [`might_have`] knows whether an unlock
//! is worth offering while the vault is locked. No key that needs the password can do that, as there
//! is none before the first unlock. So somebody with this file and the device secret can try a list of
//! websites, and find out which of them have saved sign-ins, but no more. Without the device secret,
//! the names say nothing. They are part of this file, and not in one of their own, so that the two
//! can't disagree.
//!
//! The registrable domain is there because addresses below one cost its owner nothing, so each
//! domain gets only a small part of the space. It's encrypted once more, or anyone could see which
//! addresses belong together.
//!
//! Someone who can write files could put back an older copy of this file, or of one site's cookies,
//! or take them away. An older copy brings back a sign-in that was removed since, if the website
//! still accepts it. A sealed list of all entries would only stop those who put back a single one,
//! and not a whole file, so there is none. The cookies stay unreadable, and belong to the same site.

use std::collections::{BTreeMap, HashMap};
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
/// A domain can only grow to this part of what is still free. So the more there is, the less each one
/// gets, and even many domains of the same attacker leave room for others.
const PART_OF_FREE: usize = 24;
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

    /// What it takes up in the file.
    fn size(&self) -> usize {
        size_of::<Name>() + self.sealed_domain.len() + 4 + self.cookies.len()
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

    /// The same as [`might_have`], but whatever happened to the file since.
    pub fn has(&self, site: &str) -> bool {
        self.sites.contains_key(&name(site, &self.name_key))
    }

    /// Saves one, or an error if it's refused.
    #[cfg(test)]
    pub fn put(&mut self, site: &str, cookies: &[u8], key: &Key) -> Result<()> {
        let refused = self.put_all([(site.to_owned(), cookies.into())].into_iter(), key)?;
        (refused.is_empty().then_some(())).ok_or(Error::Refused("this one isn't saved"))
    }

    /// Saves the cookies of several, each an origin such as `https://example.com`, and writes the
    /// file only once. Returns the ones that were refused, which doesn't stop the others.
    pub fn put_all(
        &mut self,
        all: impl Iterator<Item = (String, SecretBytes)>,
        key: &Key,
    ) -> Result<Vec<String>> {
        // Otherwise they could never be read again.
        crypto::open(key, KEY_CHECK, &self.key_check)?;
        let mut sites = self.sites.clone();
        let mut space = Space::used_by(&sites);
        let mut refused = Vec::new();
        for (site, cookies) in all {
            match self.add(&mut sites, &mut space, &site, cookies.reveal(), key) {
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
        space: &mut Space,
        site: &str,
        cookies: &[u8],
        key: &Key,
    ) -> Result<()> {
        if cookies.len() > MOST_PER_SITE {
            return Err(Error::Refused("this website has too many cookies"));
        }
        let domain = domain(site, &self.name_key)?;
        let name = name(site, &self.name_key);
        // Its place is free for the new one.
        let old = sites.get(&name);
        if sites.len() >= MOST_SITES && old.is_none() {
            return Err(Error::Refused("there are too many saved sign-ins"));
        }
        let new = Saved::seal(key, &name, domain, cookies);
        let before = space.domains.get(&domain).copied().unwrap_or_default();
        let (mut count, mut size) = before;
        if let Some(old) = old.filter(|old| old.domain == Some(domain)) {
            count -= 1;
            size -= old.cookies.len();
        }
        count += 1;
        size += new.cookies.len();
        let free_sites = MOST_SITES.saturating_sub(sites.len());
        let free = MOST_IN_FILE.saturating_sub(space.file);
        // The first website of a domain always has a place.
        let most_sites = MOST_SITES_PER_DOMAIN.min((free_sites / PART_OF_FREE).max(1));
        let most = MOST_PER_DOMAIN.min(free / PART_OF_FREE);
        // What a domain has already stays, so that new cookies can take the place of old ones.
        if count > most_sites.max(before.0) || size > most.max(before.1) {
            return Err(Error::Refused("this domain has too many saved sign-ins"));
        }
        let file = space.file + new.size() - old.map_or(0, Saved::size);
        if file > MOST_IN_FILE {
            return Err(Error::Refused("the saved sign-ins take up too much space"));
        }
        space.file = file;
        space.domains.insert(domain, (count, size));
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

    /// Writes everything again if the file isn't as this left it, such as when it's damaged. Nobody
    /// else changes it while the key stays the same.
    pub fn repair(&mut self) -> Result<()> {
        let found = self.look_at_file()?;
        if found == self.on_disk {
            return Ok(());
        }
        self.on_disk = found;
        self.save(self.key_check, self.sites.clone())
    }

    /// The hash of the file as it is now, or nothing if there is none.
    fn look_at_file(&self) -> Result<Option<[u8; 32]>> {
        match files::read(&self.path, MOST_IN_FILE as u64) {
            Err(Error::NotFound) => Ok(None),
            // It's far too large, or isn't a file, so no hash of ours can be this one.
            Err(Error::Damaged(_)) => Ok(Some([0; 32])),
            result => Ok(Some(crypto::sha256(&result?))),
        }
    }

    /// Encrypts everything again, after [`crate::store::change_password`] replaced the root key.
    ///
    /// Open the sign-ins with the old key first, then change the password, then call this. If it
    /// fails, it can be tried again while the old key is in memory. After a crash in between, the
    /// old key is gone for good, and `open` fails with [`Error::WrongKey`]. Then the person decides
    /// about the file, and has to sign in to websites again, but loses nothing else. Keeping the old key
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
        if self.look_at_file()? != self.on_disk {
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

/// Whether a website may have a saved sign-in, for a locked vault. No if the file is missing or
/// damaged, because then an unlock wouldn't help. If it can't be read just now, nobody knows.
pub fn might_have(path: &Path, site: &str, device: &Key) -> Result<bool> {
    let file = match files::read(path, MOST_IN_FILE as u64) {
        Err(Error::NotFound | Error::Damaged(_)) => return Ok(false),
        file => file?,
    };
    Ok(parse(&file).is_ok_and(|(_, sites)| sites.contains_key(&name(site, &name_key(device)))))
}

/// How much of the space is used.
struct Space {
    /// The size of the whole file.
    file: usize,
    /// How many websites each registrable domain has, and the size of their cookies.
    domains: HashMap<Name, (usize, usize)>,
}

impl Space {
    fn used_by(sites: &BTreeMap<Name, Saved>) -> Self {
        let mut domains = HashMap::<_, (usize, usize)>::new();
        for saved in sites.values() {
            if let Some(domain) = saved.domain {
                let (count, size) = domains.entry(domain).or_default();
                *count += 1;
                *size += saved.cookies.len();
            }
        }
        Self {
            file: file_size(sites.values()),
            domains,
        }
    }
}

fn file_size<'a>(sites: impl Iterator<Item = &'a Saved>) -> usize {
    MAGIC.len() + OVERHEAD + 4 + sites.map(Saved::size).sum::<usize>()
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
            might_have(&self.path, site, &self.device).unwrap()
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
        assert!(!might_have(&setup.path, "https://a.example", &Key::random()).unwrap());

        sign_ins.remove("https://a.example").unwrap();
        sign_ins.remove("https://a.example").unwrap();
        assert!(!setup.might_have("https://a.example") && setup.might_have("https://b.example"));
        sign_ins.remove("https://b.example").unwrap();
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
    fn many_domains_together_leave_room_for_others() {
        let setup = Setup::new();
        let mut sign_ins = setup.open().unwrap();
        // Each takes as much as it can get, in pieces that get smaller.
        let all = (0..60).flat_map(|domain| {
            (0..12).flat_map(move |halved| {
                (0..2).map(move |number| {
                    let site = format!("https://a{number}.{halved}.evil{domain}.com");
                    (site, SecretBytes::new(vec![1; MOST_PER_SITE >> halved]))
                })
            })
        });
        sign_ins.put_all(all, &setup.key).unwrap();
        let ordinary = (0..20).map(|number| {
            let site = format!("https://site{number}.com");
            (site, SecretBytes::new(vec![2; 64 * 1024]))
        });
        assert!(sign_ins.put_all(ordinary, &setup.key).unwrap().is_empty());
        assert!(fs::metadata(&setup.path).unwrap().len() > MOST_IN_FILE as u64 / 2);

        // The same with the number of websites.
        let setup = Setup::new();
        let mut sign_ins = setup.open().unwrap();
        let all = (0..60).flat_map(|domain| {
            (0..MOST_SITES_PER_DOMAIN).map(move |number| {
                let site = format!("https://a{number}.evil{domain}.com");
                (site, b""[..].into())
            })
        });
        sign_ins.put_all(all, &setup.key).unwrap();
        let ordinary = (0..500).map(|it| (format!("https://site{it}.com"), b""[..].into()));
        assert!(sign_ins.put_all(ordinary, &setup.key).unwrap().is_empty());
    }

    #[test]
    fn a_large_domain_keeps_what_it_has_when_the_file_gets_full() {
        let setup = Setup::new();
        let mut sign_ins = setup.open().unwrap();
        let large = vec![1; MOST_PER_SITE];
        let put = |sign_ins: &mut SignIns, site: &str| sign_ins.put(site, &large, &setup.key);
        put(&mut sign_ins, "https://first.com").unwrap();
        let others = (0..100).map(|number| {
            let site = format!("https://site{number}.com");
            (site, SecretBytes::new(large.clone()))
        });
        let refused = sign_ins.put_all(others, &setup.key).unwrap().len();
        assert!((1..80).contains(&refused), "{refused} were refused");
        // New cookies of the same size only take the place of the old ones.
        put(&mut sign_ins, "https://first.com").unwrap();
        assert!(put(&mut sign_ins, "https://a.first.com").is_err());

        // The same with the number of websites.
        let setup = Setup::new();
        let mut sign_ins = setup.open().unwrap();
        let own = |number| format!("https://a{number}.first.com");
        let others = (0..9_700).map(|number| format!("https://site{number}.com"));
        let all = (0..100).map(own).chain(others);
        let mut put = |all: Vec<String>| {
            let all = all.into_iter().map(|site| (site, b""[..].into()));
            sign_ins.put_all(all, &setup.key).unwrap().len()
        };
        assert_eq!(put(all.collect()), 0);
        assert_eq!((put(vec![own(0)]), put(vec![own(100)])), (0, 1));
    }

    #[test]
    fn a_saved_website_gets_new_cookies_even_if_there_is_no_room_for_others() {
        let setup = Setup::new();
        let mut sign_ins = setup.open().unwrap();
        let large = vec![1; MOST_PER_SITE - 2 * STEP];
        let hosts = (0..MOST_SITES_PER_DOMAIN).map(|number| format!("https://a{number}.b.com"));
        for (sites, cookies) in [
            // The domain is full by size, and by number.
            (
                vec!["https://a.com".to_owned(), "https://b.a.com".to_owned()],
                &*large,
            ),
            (hosts.collect(), b""),
        ] {
            for _ in 0..2 {
                let all = sites.iter().map(|site| (site.clone(), cookies.into()));
                assert!(sign_ins.put_all(all, &setup.key).unwrap().is_empty());
            }
        }
        for more in ["https://c.a.com", "https://more.b.com"] {
            let all = [(more.to_owned(), large[..].into())].into_iter();
            assert_eq!(sign_ins.put_all(all, &setup.key).unwrap(), [more]);
        }
    }

    /// Compares two times, because nobody knows how fast the computer is.
    #[test]
    fn a_full_file_takes_not_much_longer_than_an_empty_one() {
        let is_quick = || {
            let setup = Setup::new();
            let mut sign_ins = setup.open().unwrap();
            let mut save = |numbers: std::ops::Range<usize>| {
                let all = numbers.map(|it| (format!("https://a{it}.com"), b""[..].into()));
                let start = std::time::Instant::now();
                let refused = sign_ins.put_all(all, &setup.key).unwrap();
                (refused.len(), start.elapsed())
            };
            let (_, empty) = save(0..2_000);
            assert_eq!(save(2_000..MOST_SITES).0, 0);
            let (refused, full) = save(0..2_000);
            assert_eq!(refused, 0);
            assert_eq!(save(MOST_SITES..MOST_SITES + 1).0, 1);
            full < 5 * empty
        };
        // Something else may slow down one of them, but not each time.
        assert!((0..3).any(|_| is_quick()));
    }

    #[test]
    fn a_full_file_does_not_stop_the_others() {
        let setup = Setup::new();
        let mut sign_ins = setup.open().unwrap();
        let large = SecretBytes::new(vec![1; MOST_PER_SITE]);
        let mut all: Vec<_> = (0..65)
            .map(|number| (format!("https://site{number}.com"), large.clone()))
            .collect();
        all.push(("https://a.example".into(), b"one"[..].into()));
        let refused = sign_ins.put_all(all.into_iter(), &setup.key).unwrap();
        assert!((1..40).contains(&refused.len()), "{refused:?}");
        assert!(!refused.contains(&"https://a.example".to_owned()));
        // One that is there already only takes its own place again.
        let again = large.reveal();
        sign_ins
            .put("https://site0.com", again, &setup.key)
            .unwrap();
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
        ] {
            assert!(matches!(result, Err(Error::Refused(_))));
        }
        let mut sign_ins = SignIns::open(&setup.path, &new, &setup.device).unwrap();
        assert_eq!(get(&sign_ins, "https://a.example", &new).unwrap(), b"one");

        fs::remove_file(&setup.path).unwrap();
        let result = sign_ins.remove("https://a.example");
        assert!(matches!(result, Err(Error::Refused(_))));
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
