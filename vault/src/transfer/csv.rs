//! CSV files, for exchanging passwords with other browsers and password managers. They aren't
//! encrypted.
//!
//! The usual CSV libraries accept wrong quotes and guess what was meant, which would change
//! passwords. They also don't wipe their memory. So this has a small reader of its own.

use std::collections::HashMap;
use std::fs;
use std::path::Path;

use url::Url;
use zeroize::Zeroizing;

use super::{
    FileId, Fingerprint, all_there, begin_export, create, end_export, fingerprint,
    leave_out_unreadable,
};
use crate::model::{Address, Contents, Entry, Item, Login, Matching};
use crate::sites::{LONGEST_ADDRESS, Name, Shown, display_address, is_ruled_out, is_same_website};
use crate::{Error, Result, files};

const MOST_BYTES: usize = 100 * 1024 * 1024;
const MOST_ROWS: usize = 100_000;
/// In all rows together. Each one is read again for every page that wants a login.
const MOST_ADDRESSES: usize = MOST_ROWS;
/// Every field takes 16 bytes or more to read, however many there are in a row.
const MOST_COMMAS: usize = 5_000_000;

/// The file, and how many of each thing it has no place for. Tell the person about those, or they
/// may delete the vault and lose them.
pub struct Export {
    pub csv: Zeroizing<Vec<u8>>,
    pub passkeys_left_out: usize,
    /// Passwords that newer ones replaced.
    pub previous_passwords_left_out: usize,
    /// Related websites that the person allowed a login on.
    pub approved_sites_left_out: usize,
    /// Addresses that are only for one host, which the file can't say. Another program will offer
    /// the login on the whole website.
    pub matching_left_out: usize,
    /// Addresses that the person ruled out, each with the name of its login. They aren't in the file,
    /// because a row for them would mean the opposite. If they are part of a website that the login
    /// is for, another program will offer it there again.
    pub never_left_out: Vec<String>,
    /// Fields that a spreadsheet may run as a formula. Warn about opening the file in one: a
    /// website may have chosen the user name, and a formula can read the passwords in other rows.
    pub formulas: usize,
}

/// Writes all passwords the way Chrome does, which most programs can read. A login with several
/// addresses gets a row for each.
///
/// Spreadsheets run values that start with `=`, `+`, `-` or `@` as formulas. They are still
/// written as they are, because anything else would change people's passwords, but they are counted.
pub fn export_csv(contents: &Contents) -> Export {
    let mut rows: Vec<[&str; 5]> = vec![["name", "url", "username", "password", "note"]];
    let mut export = Export {
        csv: Zeroizing::default(),
        passkeys_left_out: 0,
        previous_passwords_left_out: 0,
        approved_sites_left_out: 0,
        matching_left_out: 0,
        never_left_out: Vec::new(),
        formulas: 0,
    };
    for Entry { item, .. } in &contents.items {
        let login = match item {
            Item::Login(login) => login,
            Item::Passkey(_) => {
                export.passkeys_left_out += 1;
                continue;
            }
            Item::NeverSave { .. } => continue,
        };
        export.previous_passwords_left_out += login.previous.len();
        export.approved_sites_left_out += login.approved_sites.len();
        let (never, addresses): (Vec<_>, Vec<_>) =
            (login.addresses.iter()).partition(|address| is_ruled_out(address, &login.addresses));
        let name = Name::new(&login.name);
        let never = never.iter().map(|address| Name::new(&address.url));
        (export.never_left_out)
            .extend(never.map(|address| format!("{} ({})", address.text(), name.text())));
        export.matching_left_out += (addresses.iter())
            .filter(|address| address.matching != Matching::default())
            .count();
        let mut add = |url| {
            let (password, note) = (login.password.reveal(), login.note.reveal());
            let row = [login.name.as_str(), url, &login.username, password, note];
            export.formulas += row.iter().filter(|field| is_formula(field)).count();
            rows.push(row);
        };
        addresses.iter().for_each(|address| add(&address.url));
        if addresses.is_empty() {
            add("");
        }
    }

    // Two quotes and a comma or line break for each field, and one more for every quote in it.
    let size = |field: &&str| field.len() + field.matches('"').count() + 4;
    let mut csv = Zeroizing::new(Vec::with_capacity(rows.iter().flatten().map(size).sum()));
    for row in &rows {
        for (place, field) in row.iter().enumerate() {
            csv.extend_from_slice(if place == 0 { b"\"" } else { b",\"" });
            for (place, part) in field.split('"').enumerate() {
                csv.extend_from_slice(if place == 0 { b"" } else { b"\"\"" });
                csv.extend_from_slice(part.as_bytes());
            }
            csv.push(b'"');
        }
        csv.extend_from_slice(b"\r\n");
    }
    export.csv = csv;
    export
}

/// Writes all passwords to a new file. They aren't in the result any more. `vault_folder` is for a
/// note, in case the vault ends before the file is finished: see [`super::unfinished_exports`].
pub fn write_csv(vault_folder: &Path, path: &Path, contents: &Contents) -> Result<Export> {
    let mut export = export_csv(contents);
    let note = begin_export(vault_folder, path)?;
    let result = create(path, &std::mem::take(&mut export.csv));
    match result {
        Ok(()) => end_export(vault_folder, path),
        // The file isn't from here.
        Err(Error::Refused(_)) => drop(fs::remove_file(note)),
        // Some of it may still be there: the note goes once somebody has looked and it isn't.
        Err(_) => {}
    }
    result?;
    Ok(export)
}

fn is_formula(field: &str) -> bool {
    field.starts_with(['=', '+', '-', '@', '\t', '\r'])
}

/// What was in a CSV file. Show everything but `logins` to the person before the file is deleted.
#[derive(Debug, Default)]
pub struct Import {
    /// Each with the addresses of one website only.
    pub logins: Vec<Login>,
    /// Addresses in the same rows, but of other websites. Ask the person about each one: a website
    /// can get such an address into the file by itself, with a comma in its own. Then call
    /// [`Import::add_confirmed`].
    pub other_sites: Vec<OtherSite>,
    /// How many rows were exactly the same as an earlier one, and were left out.
    pub duplicates: usize,
    /// How many rows had a two-factor code. These are never imported: next to the password, they
    /// wouldn't be a second factor.
    pub two_factor_codes: usize,
    /// How many rows asked for the master password again before filling, which this vault can't do
    /// for a single login.
    pub asked_again: usize,
    /// Addresses that were left out because nobody can say where they lead.
    pub unreadable_addresses: usize,
    /// Rows that had nothing to import, a far too long address, or couldn't be read with
    /// certainty. The row with the titles is number 1. Unless this is empty, the file has to be
    /// kept.
    pub unreadable_rows: Vec<usize>,
    /// The first row with a wrong quote or line break, which is also in `unreadable_rows`. Nothing
    /// is imported then: it's unclear where the next rows start, and a program that got one quote
    /// wrong may have done the same with those before.
    pub malformed_row: Option<usize>,
    /// The titles of other columns that had something in them, such as tags.
    pub other_columns: Vec<String>,
    /// For [`super::delete_file`].
    pub file: FileId,
}

/// An address that may only be added to a login if the person wants that.
///
/// For each one, the window has to show `name` and `username`, that this login is for `first_site`,
/// and that a yes gives its password to `site` too, both with their warnings.
#[derive(Debug)]
pub struct OtherSite {
    pub name: Name,
    pub username: Name,
    /// The website that the login is for already.
    pub first_site: Shown,
    /// The other one, which may have got into the file by itself.
    pub site: Shown,
    /// The place of the login in [`Import::logins`].
    login: usize,
    /// All of the row that are on this website.
    addresses: Vec<Address>,
    /// The answer of the person.
    pub confirmed: bool,
}

impl Import {
    /// Adds the addresses that the person confirmed to their logins, and forgets the others. Has
    /// to be called before the logins are stored.
    pub fn add_confirmed(&mut self) {
        for other in self.other_sites.drain(..) {
            if other.confirmed
                && let Some(login) = self.logins.get_mut(other.login)
            {
                login.addresses.extend(other.addresses);
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Column {
    Name,
    Address,
    /// Bitwarden puts all addresses of a login into one field.
    Addresses,
    Username,
    Password,
    Note,
    /// Bitwarden writes each extra field on a line of its own. They aren't imported.
    Fields,
    TwoFactor,
    /// Whether Bitwarden asks for the master password again.
    AskAgain,
    /// Not worth mentioning.
    Unimportant,
    Other,
}

impl Column {
    fn from_title(title: &str) -> Self {
        let title = Zeroizing::new(title.trim().to_ascii_lowercase());
        match title.as_str() {
            "name" | "title" => Self::Name,
            "url" | "website" => Self::Address,
            "login_uri" => Self::Addresses,
            "username" | "login_username" => Self::Username,
            "password" | "login_password" => Self::Password,
            "note" | "notes" | "notesplain" => Self::Note,
            "fields" => Self::Fields,
            "otpauth" | "login_totp" | "totp" | "otp" => Self::TwoFactor,
            // Firefox
            "httprealm"
            | "formactionorigin"
            | "guid"
            | "timecreated"
            | "timelastused"
            | "timepasswordchanged" => Self::Unimportant,
            // Bitwarden and 1Password
            "reprompt" => Self::AskAgain,
            "type" | "favorite" | "archived" => Self::Unimportant,
            _ => Self::Other,
        }
    }
}

/// Reads the CSV files of Chrome, Edge, Firefox, Zen, Safari, Bitwarden and 1Password. The columns
/// are found by their titles, in any order.
pub fn import_csv(data: &[u8]) -> Result<Import> {
    let import = read_rows(data)?;
    let file = FileId::of(data);
    Ok(Import { file, ..import })
}

/// Reads a file with [`import_csv`].
pub fn read_csv(path: &Path) -> Result<Import> {
    import_csv(&files::read(path, MOST_BYTES as u64)?)
}

fn read_rows(data: &[u8]) -> Result<Import> {
    if data.len() > MOST_BYTES || data.iter().filter(|byte| **byte == b',').count() > MOST_COMMAS {
        return Err(Error::Refused("the file is too large"));
    }
    let mut data = data.strip_prefix(b"\xef\xbb\xbf").unwrap_or(data);
    let mut import = Import::default();
    let mut columns = Vec::new();
    // Without titles, these are really the first passwords, so they are wiped too.
    let mut titles = Vec::new();
    let first = split_row(&mut data);
    let quotes_titles = first.as_ref().is_some_and(Row::has_all_quotes);
    let first = first.and_then(|row| row.texts());
    for title in first.iter().flatten() {
        let mut column = Column::from_title(title);
        if column != Column::Unimportant && columns.contains(&column) {
            // Only the first one is used, so the person should hear about the second.
            column = Column::Other;
        }
        columns.push(column);
        titles.push((Zeroizing::new(title.trim().to_owned()), false));
    }
    let has = |column| columns.contains(&column);
    let has_address = has(Column::Address) || has(Column::Addresses);
    if !has(Column::Password) || !(has(Column::Username) || has_address) {
        return Err(Error::Refused(
            "the file doesn't start with the titles of its columns, or has no passwords",
        ));
    }

    let (quotes_little, quotes_nothing) = leaves_out_quotes(data, &columns);
    let mut logins = Vec::new();
    let mut addresses = 0;
    let mut number = 1;
    while !data.is_empty() {
        number += 1;
        if number > MOST_ROWS + 1 {
            return Err(Error::Refused("the file has too many rows"));
        }
        let Some(row) = split_row(&mut data) else {
            return Ok(Import {
                unreadable_rows: vec![number],
                malformed_row: Some(number),
                ..Import::default()
            });
        };
        // A program that never adds quotes can't have written the titles with them.
        let is_quoted = quotes_titles && row.has_all_quotes();
        let certain = row.fields.len() == columns.len()
            && (is_quoted || !row.may_hide_others(&columns))
            && !(quotes_little && row.imported(&columns).any(has_needless_quotes))
            && !(quotes_nothing && row.imported(&columns).any(has_quotes));
        let texts = if certain { row.texts() } else { None };
        match texts.and_then(|texts| read_login(&texts, &columns, &mut titles, &mut import)) {
            Some((login, others)) => {
                addresses += login.addresses.len() + others.len();
                logins.push((login, others));
            }
            None => import.unreadable_rows.push(number),
        }
        if addresses > MOST_ADDRESSES {
            return Err(Error::Refused("the file has too many addresses"));
        }
    }

    let used = titles.into_iter().filter(|(_, used)| *used);
    import.other_columns = used.map(|(title, _)| title.to_string()).collect();
    import.duplicates = remove_duplicates(&mut logins);
    for (place, (login, others)) in logins.into_iter().enumerate() {
        // Without a first website, there are no others.
        if let Some(first) = login.addresses.iter().find(|address| !is_app(address)) {
            let mut asked = HashMap::new();
            for address in others {
                let site = display_address(&address.url);
                let next = import.other_sites.len();
                let question = *asked.entry(site.text.clone()).or_insert(next);
                if let Some(other) = import.other_sites.get_mut(question) {
                    other.addresses.push(address);
                    continue;
                }
                import.other_sites.push(OtherSite {
                    name: Name::new(&login.name),
                    username: Name::new(&login.username),
                    first_site: display_address(&first.url),
                    site,
                    login: place,
                    addresses: vec![address],
                    confirmed: false,
                });
            }
        }
        import.logins.push(login);
    }
    Ok(import)
}

/// A row as it is in the file, with all quotes.
struct Row<'a> {
    all: &'a [u8],
    fields: Vec<&'a [u8]>,
}

/// Takes the first row off `data`, and the empty lines around it. `None` if a quote or line break
/// in it is wrong. Then it's unclear where the row ends.
fn split_row<'a>(data: &mut &'a [u8]) -> Option<Row<'a>> {
    skip_empty_lines(data);
    let all = *data;
    let mut fields = Vec::new();
    loop {
        let size = match data.first() {
            Some(b'"') => quoted_size(data)?,
            _ => data
                .iter()
                .position(|byte| b",\"\r\n".contains(byte))
                .unwrap_or(data.len()),
        };
        let (field, after) = data.split_at(size);
        fields.push(field);
        // Nothing else may follow, neither after a closing quote nor inside a field without quotes.
        match after {
            [b',', rest @ ..] => *data = rest,
            [] | [b'\n', ..] | [b'\r', b'\n', ..] => {
                *data = after;
                skip_empty_lines(data);
                let (all, _) = all.split_at(all.len() - after.len());
                return Some(Row { all, fields });
            }
            _ => return None,
        }
    }
}

fn skip_empty_lines(data: &mut &[u8]) {
    while let [b'\n', rest @ ..] | [b'\r', b'\n', rest @ ..] = *data {
        *data = rest;
    }
}

/// How long the field at the start of `data` is, with its quotes. `None` if it doesn't end.
fn quoted_size(data: &[u8]) -> Option<usize> {
    let mut size = 1;
    loop {
        size += data.get(size..)?.iter().position(|byte| *byte == b'"')? + 1;
        // Two quotes stand for one in the text.
        if data.get(size) != Some(&b'"') {
            return Some(size);
        }
        size += 1;
    }
}

/// Whether the program behind this file leaves out quotes that aren't needed, as Chrome does.
/// Firefox never leaves them out. And whether it seems to leave out all of them, because a row has too
/// many commas, or quotes without a reason. Then no quotes are its own.
fn leaves_out_quotes(mut data: &[u8], columns: &[Column]) -> (bool, bool) {
    let (mut leaves_out, mut adds_none) = (false, false);
    while !data.is_empty() {
        let Some(row) = split_row(&mut data) else {
            return (false, false);
        };
        let is_bare = |field: &[u8]| !field.is_empty() && !field.starts_with(b"\"");
        if row.fields.len() == columns.len() {
            leaves_out |= row.imported(columns).any(is_bare);
            adds_none |= row.imported(columns).any(has_needless_quotes);
        } else {
            adds_none |= row.fields.len() > columns.len();
        }
    }
    (leaves_out, leaves_out && adds_none)
}

fn has_quotes(field: &[u8]) -> bool {
    field.len() > 2 && field.starts_with(b"\"")
}

/// Whether a field has quotes around it for no reason. In a file that leaves those out, they are
/// probably part of the password. Some programs find reasons that others don't, so in doubt there
/// is one.
fn has_needless_quotes(field: &[u8]) -> bool {
    let quoted = field
        .strip_prefix(b"\"")
        .and_then(|rest| rest.strip_suffix(b"\""));
    quoted.is_some_and(|text| {
        let has_reason = |byte: &u8| b",;\"".contains(byte) || byte.is_ascii_control();
        let at_an_end = |byte: Option<&u8>| byte.is_none_or(|byte| *byte == b' ');
        !text.iter().any(has_reason)
            && !at_an_end(text.first())
            && !at_an_end(text.last())
            && !text.starts_with(b"\xef\xbb\xbf")
    })
}

impl<'a> Row<'a> {
    fn has_all_quotes(&self) -> bool {
        self.fields.iter().all(|field| field.starts_with(b"\""))
    }

    /// The fields that become part of a login.
    fn imported(&self, columns: &[Column]) -> impl Iterator<Item = &'a [u8]> {
        let ignored = [
            Column::Fields,
            Column::TwoFactor,
            Column::AskAgain,
            Column::Unimportant,
            Column::Other,
        ];
        (self.fields.iter().zip(columns))
            .filter(move |(_, column)| !ignored.contains(column))
            .map(|(field, _)| *field)
    }

    /// The fields without their quotes. `None` if they aren't text.
    fn texts(&self) -> Option<Vec<Zeroizing<String>>> {
        let texts = self.fields.iter().map(|field| {
            let field = str::from_utf8(field).ok()?;
            let quoted = field
                .strip_prefix('"')
                .and_then(|rest| rest.strip_suffix('"'));
            // Large enough from the start, because a string that grows leaves copies behind.
            let mut text = Zeroizing::new(String::with_capacity(field.len()));
            for (place, part) in quoted.unwrap_or(field).split("\"\"").enumerate() {
                text.push_str(if place == 0 { "" } else { "\"" });
                text.push_str(part);
            }
            Some(text)
        });
        texts.collect()
    }

    /// Whether this looks like several rows from a program that never adds quotes. If one password
    /// starts with a quote and a later one ends with one, everything between them seems to be a
    /// single value, and all but one of the logins would be lost without a word.
    fn may_hide_others(&self, columns: &[Column]) -> bool {
        // Only these really have line breaks.
        let mut extra_fields_have_one = false;
        for (field, column) in self.fields.iter().zip(columns) {
            if field.iter().any(|byte| b"\r\n".contains(byte)) {
                match column {
                    Column::Note => {}
                    Column::Fields => extra_fields_have_one = true,
                    _ => return true,
                }
            }
        }
        let is_address = |column: &Column| matches!(column, Column::Address | Column::Addresses);
        let address = columns.iter().position(is_address);
        // More commas than needed can belong to the password.
        let is_wide =
            |line: &[u8]| line.iter().filter(|byte| **byte == b',').count() + 1 >= columns.len();
        let mut lines = self.all.split(|byte| *byte == b'\n');
        lines.next().is_some_and(is_wide)
            && lines.any(|line| {
                // Without a look at the address, a list in a note could seem to be a row too.
                let address = address.and_then(|place| line.split(|byte| *byte == b',').nth(place));
                is_wide(line)
                    && (extra_fields_have_one
                        || address.is_none_or(|text| text.iter().any(|byte| b".:".contains(byte))))
            })
    }
}

/// A login with the addresses of the first website in its row, and the row's other addresses.
type Found = (Login, Vec<Address>);

/// `None` if there is nothing to import, an address is too long, or it's unclear what the
/// addresses are, or which is the first. Notes without a password are kept, as a login.
fn read_login(
    fields: &[Zeroizing<String>],
    columns: &[Column],
    titles: &mut [(Zeroizing<String>, bool)],
    import: &mut Import,
) -> Option<Found> {
    let mut login = Login::default();
    for ((field, column), (_, used)) in fields.iter().zip(columns).zip(titles) {
        if field.is_empty() {
            continue;
        }
        match column {
            Column::Name => login.name = field.to_string(),
            Column::Address => login.addresses.push(address(field)),
            Column::Addresses => login.addresses.extend(split_addresses(field)?),
            Column::Username => login.username = field.to_string(),
            Column::Password => login.password = field.as_str().into(),
            Column::Note => login.note = field.as_str().into(),
            Column::TwoFactor => import.two_factor_codes += 1,
            Column::AskAgain => import.asked_again += usize::from(field.trim() != "0"),
            Column::Unimportant => {}
            Column::Fields | Column::Other => *used = true,
        }
    }
    let too_long = |address: &Address| address.url.len() > LONGEST_ADDRESS;
    if login.addresses.iter().any(too_long) {
        return None;
    }
    let mut others = take_other_sites(&mut login.addresses);
    let left_out = leave_out_unreadable(&mut login.addresses) + leave_out_unreadable(&mut others);
    let empty = login.addresses.is_empty()
        && login.username.is_empty()
        && login.password.reveal().is_empty()
        && login.note.reveal().is_empty();
    // The person couldn't be asked about the others without the first website.
    if empty || !others.is_empty() && login.addresses.iter().all(is_app) {
        return None;
    }
    import.unreadable_addresses += left_out;
    Some((login, others))
}

/// Leaves only the first website, and the phone apps in front of it, which no page can add.
/// Anything else, even another app, may come from a comma in the first address.
fn take_other_sites(addresses: &mut Vec<Address>) -> Vec<Address> {
    let mut places = addresses.iter().enumerate();
    let Some((first, website)) = places.find(|(_, address)| !is_app(address)) else {
        return Vec::new();
    };
    let website = website.url.clone();
    let mut place = 0;
    let is_other = |address: &mut Address| {
        place += 1;
        place > first && !is_same_website(&website, &address.url)
    };
    addresses.extract_if(.., is_other).collect()
}

fn is_app(address: &Address) -> bool {
    (["androidapp://", "iosapp://"].iter()).any(|start| address.url.starts_with(start))
}

/// Some programs allow addresses such as `example.com`, which wouldn't match any page.
fn address(text: &str) -> Address {
    let url = if is_host(text) {
        format!("https://{text}")
    } else {
        text.to_owned()
    };
    Address {
        url,
        matching: Matching::default(),
    }
}

/// Whether this is a web address without `https://`. Not if it could be anything else, such as
/// `mailto:me@example.com`, which would lead to a website that nobody meant.
fn is_host(text: &str) -> bool {
    let host = text.split(['/', '?', '#']).next().unwrap_or_default();
    let (host, port) = host.split_once(':').unwrap_or((host, ""));
    host.contains('.')
        && port.bytes().all(|byte| byte.is_ascii_digit())
        && !text.contains('@')
        && !text.contains("://")
        && Url::parse(&format!("https://{text}")).is_ok()
}

/// Bitwarden joins addresses with commas, but addresses can contain commas too. A new one starts
/// after a comma that can't be part of the one before, or if what follows starts like `https://`.
/// That can still be wrong, so [`take_other_sites`] looks at them all.
/// `None` if it's unclear, as in `https://example.com/login,example.org`.
fn split_addresses(text: &str) -> Option<Vec<Address>> {
    let mut found: Vec<String> = Vec::new();
    let mut in_host = true;
    for part in text.split(',') {
        let scheme = part.split_once("://").filter(|(scheme, _)| {
            !scheme.is_empty() && scheme.bytes().all(|byte| byte.is_ascii_alphanumeric())
        });
        match found.last_mut() {
            Some(_) if !in_host && scheme.is_none() && is_host(part) => return None,
            Some(last) if !in_host && scheme.is_none() => {
                last.push(',');
                last.push_str(part);
            }
            _ => {
                let rest = scheme.map_or(part, |(_, rest)| rest);
                in_host = !rest.contains(['/', '?', '#']);
                found.push(part.to_owned());
            }
        }
    }
    let found = found.iter().filter(|text| !text.is_empty());
    Some(found.map(|text| address(text)).collect())
}

/// Keeps the first of each. Returns how many went.
fn remove_duplicates(logins: &mut Vec<Found>) -> usize {
    let prints = logins.iter().map(fingerprint).enumerate();
    let mut order: Zeroizing<Vec<(Fingerprint, usize)>> =
        Zeroizing::new(prints.map(|(place, print)| (print, place)).collect());
    order.sort_unstable();
    let mut repeated = vec![false; logins.len()];
    for pair in order.windows(2) {
        if let [(first, _), (second, place)] = pair
            && first == second
            && let Some(repeated) = repeated.get_mut(*place)
        {
            *repeated = true;
        }
    }
    let before = logins.len();
    let mut repeated = repeated.into_iter();
    logins.retain(|_| repeated.next() != Some(true));
    before - logins.len()
}

/// Makes sure that the whole file was read, the person was asked about other websites, and every
/// login is in the vault, unchanged. Only then may the file be deleted. `stored` has to be read
/// back from the vault, not from memory.
pub fn check_import(import: &Import, stored: &Contents) -> Result<()> {
    let is_complete = import.malformed_row.is_none() && import.unreadable_rows.is_empty();
    if !is_complete || import.logins.is_empty() {
        return Err(Error::Refused("not everything in the file was read"));
    }
    check_stored(import, stored)
}

/// The same without the rows that couldn't be read. So the file has to stay.
pub fn check_stored(import: &Import, stored: &Contents) -> Result<()> {
    if !import.other_sites.is_empty() {
        return Err(Error::Refused("nobody was asked about the other websites"));
    }
    let there = stored.items.iter().filter_map(|entry| match &entry.item {
        Item::Login(login) => Some(fingerprint(login)),
        _ => None,
    });
    let wanted = import.logins.iter().map(fingerprint).collect();
    if all_there(Zeroizing::new(wanted), Zeroizing::new(there.collect())) {
        Ok(())
    } else {
        Err(Error::Damaged("not every password arrived"))
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::model::{Algorithm, Passkey};
    use crate::sites::{self, Fit, Page};

    fn login(name: &str, urls: &[&str], username: &str, password: &str, note: &str) -> Login {
        let addresses = urls.iter().map(|url| Address {
            url: (*url).into(),
            matching: Matching::WholeSite,
        });
        Login {
            name: name.into(),
            addresses: addresses.collect(),
            approved_sites: vec![],
            username: username.into(),
            password: password.into(),
            note: note.into(),
            previous: vec![],
        }
    }

    fn contents(logins: &[Login]) -> Contents {
        let items = logins.iter().cloned().map(Item::Login);
        Contents {
            made: 0,
            items: items.map(Entry::new).collect(),
            ..Contents::default()
        }
    }

    fn fit(login: &Login, origin: &str) -> Fit {
        let about = Item::Login(login.clone()).about();
        sites::fits(&Page::of_site(origin).unwrap(), &about)
    }

    fn import(text: &str) -> Import {
        import_csv(text.as_bytes()).unwrap()
    }

    #[test]
    fn exports_a_row_for_each_address() {
        let mut contents = contents(&[
            login(
                "A",
                &["https://a.test/", "https://b.test/"],
                "me",
                "=1+1",
                "",
            ),
            login("B", &[], "", "say \"hi\"", "a\nb"),
        ]);
        contents.items.push(Entry::new(Item::Passkey(Passkey {
            rp_id: "a.test".into(),
            rp_name: String::new(),
            user_handle: vec![],
            user_name: String::new(),
            user_display_name: String::new(),
            credential_id: vec![],
            algorithm: Algorithm::MlDsa44,
            private_key: (&[1; 32][..]).into(),
        })));
        // No other program knows this, and nobody misses it.
        contents.items.push(Entry::new(Item::NeverSave {
            site: "c.test".into(),
        }));
        let export = export_csv(&contents);
        assert_eq!(export.passkeys_left_out, 1);
        assert_eq!(export.previous_passwords_left_out, 0);
        assert_eq!(
            str::from_utf8(&export.csv).unwrap(),
            "\"name\",\"url\",\"username\",\"password\",\"note\"\r\n\
             \"A\",\"https://a.test/\",\"me\",\"=1+1\",\"\"\r\n\
             \"A\",\"https://b.test/\",\"me\",\"=1+1\",\"\"\r\n\
             \"B\",\"\",\"\",\"say \"\"hi\"\"\",\"a\nb\"\r\n"
        );
    }

    #[test]
    fn counts_what_the_file_has_no_place_for() {
        let mut full = login("A", &["https://a.test/"; 3], "me", "1", "");
        full.replace_password("2".into());
        full.replace_password("3".into());
        full.approved_sites = vec!["b.test".into()];
        full.addresses[0].matching = Matching::ExactHost;
        full.addresses[1].matching = Matching::Never;
        let export = export_csv(&contents(&[full.clone(), full]));
        assert_eq!(export.passkeys_left_out, 0);
        assert_eq!(export.previous_passwords_left_out, 4);
        assert_eq!(export.approved_sites_left_out, 2);
        assert_eq!(export.matching_left_out, 0);
        assert_eq!(export.never_left_out.len(), 6);

        let mut some = login(
            "A",
            &["https://a.example.com/", "https://b.test/"],
            "",
            "",
            "",
        );
        some.addresses[0].matching = Matching::ExactHost;
        let export = export_csv(&contents(&[some]));
        assert_eq!(export.matching_left_out, 1);
        assert!(export.never_left_out.is_empty());
    }

    #[test]
    fn counts_what_a_spreadsheet_would_run() {
        let logins = [
            login(
                "=A",
                &["https://a.test/", "https://b.test/"],
                "+1",
                "a=1",
                "",
            ),
            login("-", &[], "@me", "\tx", "\ry"),
            login("a", &[], " =1", "\"=1\"", "1-1"),
        ];
        let export = export_csv(&contents(&logins));
        assert_eq!(export.formulas, 2 * 2 + 4);
        let import = import_csv(&export.csv).unwrap();
        assert_eq!(import.logins[2..], logins[1..]);
    }

    #[test]
    fn keeps_difficult_values() {
        let long = "🔑\",\r\n'\\".repeat(100_000);
        let logins = [
            login(
                "comma, quote \"",
                &["https://a.test/?a=1,2"],
                " me ",
                "a,b\"\"c",
                "\"\n\r\n\r",
            ),
            login("", &["https://a.test/"], "👩‍👩‍👧", "\0\t \u{feff}", ""),
            login("long", &["https://a.test/"], "=SUM(A1)", &long, &long),
        ];
        let export = export_csv(&contents(&logins));
        let import = import_csv(&export.csv).unwrap();
        assert_eq!(import.logins, logins);
        assert!(import.unreadable_rows.is_empty() && import.other_columns.is_empty());
        check_import(&import, &contents(&logins)).unwrap();
    }

    #[test]
    fn reads_what_each_program_writes() {
        let url = "https://a.test/";
        let full = [login("A", &[url], "me", "pass", "hi")];
        let nameless = [login("", &[url], "me", "pass", "")];

        // Chrome and Edge
        let found = import("name,url,username,password,note\nA,https://a.test/,me,pass,hi\n");
        assert_eq!(found.logins, full);

        // Firefox and Zen
        let found = import(
            "\"url\",\"username\",\"password\",\"httpRealm\",\"formActionOrigin\",\"guid\",\
             \"timeCreated\",\"timeLastUsed\",\"timePasswordChanged\"\r\n\
             \"https://a.test/\",\"me\",\"pass\",,\"https://a.test\",\"{1}\",\"1\",\"2\",\"3\"\r\n",
        );
        assert_eq!(found.logins, nameless);
        assert!(found.other_columns.is_empty());

        // Safari
        let found = import(
            "Title,URL,Username,Password,Notes,OTPAuth\n\
             A,https://a.test/,me,pass,hi,otpauth://totp/x?secret=ABC\n",
        );
        assert_eq!(found.logins, full);
        assert_eq!(found.two_factor_codes, 1);

        // Bitwarden
        let found = import(
            "folder,favorite,type,name,notes,fields,reprompt,login_uri,login_username,\
             login_password,login_totp\n\
             ,1,login,A,hi,,1,https://a.test/,me,pass,ABC\n\
             Work,,note,Door,code 1,\"PIN: 1\",0,,,,\n",
        );
        assert_eq!(found.logins[..1], full);
        assert_eq!(found.logins[1..], [login("Door", &[], "", "", "code 1")]);
        assert_eq!(found.two_factor_codes, 1);
        assert_eq!(found.asked_again, 1);
        assert_eq!(found.other_columns, ["folder", "fields"]);

        // 1Password
        let found = import(
            "Title,Url,Username,Password,OTPAuth,Favorite,Archived,Tags,Notes\n\
             A,https://a.test/,me,pass,,false,false,home,hi\n",
        );
        assert_eq!(found.logins, full);
        assert_eq!(found.two_factor_codes, 0);
        assert_eq!(found.other_columns, ["Tags"]);

        // Any order and case, with a byte order mark, and without a last line break
        let found = import("\u{feff}\"PASSWORD\", Url ,UserName\r\npass,https://a.test/,me");
        assert_eq!(found.logins, nameless);
    }

    #[test]
    fn reports_rows_that_it_can_not_read() {
        let mut data = b"url,username,password,password\n\
            https://a.test/,me,1,\n\
            https://a.test/,me\n\
            https://a.test/,me,2,,more\n\
            ,,,\n"
            .to_vec();
        data.extend_from_slice(b"https://a.test/,me,\xff,\nhttps://a.test/,me,3,second\n");
        let found = import_csv(&data).unwrap();
        assert_eq!(found.unreadable_rows, [3, 4, 5, 6]);
        assert_eq!(found.logins.len(), 2);
        assert_eq!(found.logins[1].password.reveal(), "3");
        assert_eq!(found.other_columns, ["password"]);
    }

    #[test]
    fn imports_nothing_if_quotes_are_wrong() {
        let good = "https://a.test/,me,1\nhttps://b.test/,me,\"2\"\n";
        for bad in [
            "https://c.test/,me,\"abc\"def\n",
            "https://c.test/,me,\"pa\\\"ss\"\n",
            "https://c.test/,me,pa\"ss\n",
            "https://c.test/,me, \"3\"\n",
            "https://c.test/,me,\"3\" \n",
            "https://c.test/,\"me\"x,3\n",
            // Two passwords without the quotes that they need.
            "https://c.test/,me,\"3\nhttps://d.test/,me,\"4\n",
            // Cut off, or a quote that never ends.
            "https://c.test/,me,\"",
            "https://c.test/,me,\"3",
            "https://c.test/,me,\"3\"\"",
            "https://c.test/,me,\"3\nhttps://d.test/,me,4\n",
            // A line break without quotes, and not at the end of a line.
            "https://c.test/,me,3\r4\n",
        ] {
            let found = import(&format!("url,username,password\n{good}{bad}{good}"));
            assert_eq!(found.unreadable_rows, [4], "{bad:?}");
            assert_eq!(found.malformed_row, Some(4), "{bad:?}");
            assert!(found.logins.is_empty(), "{bad:?}");
            let found = import(&format!("url,username,password\n{good}{bad}"));
            assert_eq!(found.unreadable_rows, [4], "{bad:?}");
            assert_eq!(found.malformed_row, Some(4), "{bad:?}");
            assert!(found.logins.is_empty(), "{bad:?}");
        }
    }

    #[test]
    fn reports_rows_that_may_hide_others() {
        // Correct CSV, but more likely several rows without the quotes that they need.
        for (titles, bad) in [
            (
                "url,username,password",
                "https://b.test/,me,\"2\nhttps://c.test/,me,3\"",
            ),
            (
                "url,username,password",
                "b.test,me,\"2,2\r\nc.test,me,3\r\nd.test,me,4,4\"",
            ),
            ("url,username,password", "b.test,me,\"2\nc.test,me,3,3\""),
            (
                "url,username,password,note",
                "b.test,me,\"2,x\nc.test,me,3\",y",
            ),
            (
                "url,username,password,note",
                "b.test,me,2,\"x\nc.test,me,3,y\"",
            ),
            (
                "name,url,username,password",
                "\"B,b.test,me,2\nC\",c.test,me,3",
            ),
            ("username,password", "me,\"2\nyou,3\""),
            (
                "name,url,username,password",
                "B,https://b.test,me,\"2\nC,router,you,3\"",
            ),
            ("url,username,password", "b.test,me,\"2\r\n3\""),
            ("url,username,password", "b.test,\"me\ryou\",2"),
        ] {
            let count = titles.split(',').count();
            let good = vec!["a.b"; count].join(",");
            let found = import(&format!("{titles}\n{good}\n{bad}\n{good}x\n"));
            assert_eq!(found.unreadable_rows, [3], "{bad:?}");
            assert_eq!(found.malformed_row, None, "{bad:?}");
            assert_eq!(found.logins.len(), 2, "{bad:?}");
        }
    }

    #[test]
    fn the_extra_fields_of_bitwarden_can_have_several_lines() {
        let titles = "folder,favorite,type,name,notes,fields,reprompt,login_uri,login_username,\
                      login_password,login_totp\n";
        let good = ",,login,A,,\"PIN: 1\nColor: red\",0,https://a.test/,me,pass,\n";
        let found = import(&format!("{titles}{good}"));
        let expected = login("A", &["https://a.test/"], "me", "pass", "");
        assert_eq!(found.logins, std::slice::from_ref(&expected));
        assert!(found.unreadable_rows.is_empty());
        assert_eq!(found.other_columns, ["fields"]);

        // Two rows without the quotes that they need. The second one is a login or a note.
        for second in ["C,,y\",0,https://c.test/,you,3,", "C,code 1,y\",0,,,,"] {
            let bad = format!(",,login,B,hi,\"x,0,https://b.test/,me,2,\n,,login,{second}\n");
            let found = import(&format!("{titles}{good}{bad}{good}"));
            assert_eq!(found.unreadable_rows, [3], "{second}");
            assert_eq!((found.logins.len(), found.duplicates), (1, 1), "{second}");
        }
        // Nobody knows where this one ends.
        let found = import(&format!("{titles}{good},,login,B,,\"x\n{good}"));
        assert_eq!(found.malformed_row, Some(3));
        assert!(found.logins.is_empty());
    }

    #[test]
    fn keeps_quoted_values_with_line_breaks() {
        for (name, note) in [
            ("A, B", "eggs, milk\nflour, sugar, salt, rice, tea\n"),
            ("A, B", "\"\n\"\n\n,,\n"),
            ("A, B", "\r\r\n\n"),
        ] {
            let logins = [login(name, &["https://a.test/"], "me", "\"1", note)];
            let quoted = |text: &str| format!("\"{}\"", text.replace('"', "\"\""));
            let found = import(&format!(
                "name,url,username,password,note\r\n{},https://a.test/,me,\"\"\"1\",{}\r\n",
                quoted(name),
                quoted(note)
            ));
            assert_eq!(found.logins, logins);
            assert!(found.unreadable_rows.is_empty());
            let found = import_csv(&export_csv(&contents(&logins)).csv).unwrap();
            assert_eq!(found.logins, logins);
        }
    }

    #[test]
    fn reports_quotes_that_may_belong_to_a_password() {
        let titles = "url,username,password,note,tags\n";
        for (bad, rows) in [
            ("a.test,me,\"abc\",,\n", vec![2]),
            ("a.test,me,1,,\nb.test,\"me\",\"2\",,\n", vec![3]),
            ("a.test,\"me\",1,\"hi\",\n", vec![2]),
        ] {
            assert_eq!(import(&format!("{titles}{bad}")).unreadable_rows, rows);
        }
        for good in [
            // All of these have a reason, at least for some programs.
            "a.test,\"a,b\",\" 1\",\"a \"\"b\"\"\",\n",
            "a.test,me,\"a;b\",\"\",\"\"\n",
            // Not imported.
            "a.test,me,1,,\"home\"\n",
            // Everything has quotes, except empty fields and what isn't imported.
            "\"a.test\",\"me\",\"abc\",,1\n",
        ] {
            let found = import(&format!("{titles}{good}"));
            assert_eq!(found.logins.len(), 1, "{good}");
        }
    }

    #[test]
    fn reports_quotes_with_a_reason_if_the_program_never_adds_any() {
        let titles = "name,url,username,password\n";
        let row = "A,a.test,me,\"a,b\"\n";
        let good = "B,b.test,me,1\n";
        let found = import(&format!("{titles}{row}{good}"));
        assert_eq!(found.logins.len(), 2);
        assert_eq!(found.logins[0].password.reveal(), "a,b");
        // A password with a comma and no quotes, and one with quotes that aren't needed.
        for telling in ["C,c.test,me,a,b\n", "C,c.test,me,\"ab\"\n"] {
            for text in [[row, telling, good], [telling, row, good]] {
                let found = import(&format!("{titles}{}", text.concat()));
                assert_eq!(found.unreadable_rows, [2, 3], "{telling}");
                assert_eq!(found.logins.len(), 1, "{telling}");
            }
        }
        // An empty field loses nothing.
        let found = import(&format!("{titles}\"\",a.test,me,1\nC,c.test,me,a,b\n"));
        assert_eq!((found.logins.len(), found.unreadable_rows), (1, vec![3]));
        // A program that always adds them has written the others.
        let quoted = "\"A\",\"a.test\",\"me\",\"a,b\"\n";
        let found = import(&format!("{titles}{quoted}x\n"));
        assert_eq!((found.logins.len(), found.unreadable_rows), (1, vec![3]));
    }

    #[test]
    fn merges_only_exact_duplicates() {
        let found = import(
            "url,username,password\n\
             https://a.test/,b,1\n\
             https://a.test/,a,1\n\
             https://a.test/,b,1\n\
             https://a.test/,b,2\n\
             https://a.test/,b,1\n",
        );
        assert_eq!(found.duplicates, 2);
        let left = found.logins.iter();
        let left: Vec<_> = left
            .map(|login| (&*login.username, login.password.reveal()))
            .collect();
        assert_eq!(left, [("b", "1"), ("a", "1"), ("b", "2")]);
    }

    #[test]
    fn splits_the_addresses_of_bitwarden() {
        let split = |text| -> Vec<String> {
            let found = split_addresses(text).unwrap().into_iter();
            found.map(|address| address.url).collect()
        };
        assert_eq!(split("https://a.test"), ["https://a.test"]);
        assert_eq!(
            split("https://a.test/x,http://b.test,androidapp://c.d"),
            ["https://a.test/x", "http://b.test", "androidapp://c.d"]
        );
        assert_eq!(
            split("a.test,b.test:8080"),
            ["https://a.test", "https://b.test:8080"]
        );
        let commas = "https://a.test/?q=1,2,next=https://b.test";
        assert_eq!(split(commas), [commas]);
        assert_eq!(split(","), [""; 0]);
        for unclear in [
            "https://a.test/login,b.test",
            "https://a.test/?q=1,b.test:80/x",
            "a.test/login,https://b.test/,c.test/x",
        ] {
            assert_eq!(split_addresses(unclear), None, "{unclear}");
            let found = import(&format!("login_uri,password\n\"{unclear}\",1\na.test,2\n"));
            assert_eq!((found.unreadable_rows, found.logins.len()), (vec![2], 1));
        }
    }

    #[test]
    fn a_comma_never_adds_another_website() {
        for uri in [
            "https://www.example.com/login?x=,https://example.org/",
            "https://www.example.com/#,https://example.org/",
            "https://www.example.com,https://example.org/",
        ] {
            let found = import(&format!("login_uri,login_password\n\"{uri}\",1\n"));
            assert_eq!(fit(&found.logins[0], "https://example.com"), Fit::Yes);
            assert_eq!(fit(&found.logins[0], "https://example.org"), Fit::No);
        }
    }

    #[test]
    fn other_websites_are_added_only_after_asking() {
        let mut found = import(
            "login_uri,login_username,login_password\n\
             https://example.com/,a,1\n\
             https://example.com/,a,1\n\
             \"https://example.com/a,https://www.example.com/b\",b,2\n\
             \"https://example.com/,https://example.org/,https://example.net/\",c,3\n\
             \"https://example.com/,https://evil.test/\",c,3\n\
             \"androidapp://a.b,https://example.com,http://example.com,androidapp://c.d\",d,4\n",
        );
        assert_eq!(found.duplicates, 1);
        let urls = |login: &Login| -> Vec<String> {
            login
                .addresses
                .iter()
                .map(|address| address.url.clone())
                .collect()
        };
        let list: Vec<_> = found.logins.iter().map(urls).collect();
        let one = ["https://example.com/"];
        assert_eq!(list[..1], [one]);
        assert_eq!(
            list[1],
            ["https://example.com/a", "https://www.example.com/b"]
        );
        assert_eq!(list[2..4], [one, one]);
        assert_eq!(list[4], ["androidapp://a.b", "https://example.com"]);
        let others = found.other_sites.iter();
        let others: Vec<_> = others
            .map(|other| (other.login, &*other.addresses[0].url))
            .collect();
        assert_eq!(
            others,
            [
                (2, "https://example.org/"),
                (2, "https://example.net/"),
                (3, "https://evil.test/"),
                (4, "http://example.com"),
                (4, "androidapp://c.d"),
            ]
        );

        let [_, _, evil, _, app] = &found.other_sites[..] else {
            panic!("{:?}", found.other_sites);
        };
        assert_eq!(evil.username.text(), "c");
        assert_eq!(evil.first_site.text, "example.com");
        assert_eq!(evil.site.text, "evil.test");
        assert_eq!(app.first_site.text, "example.com");
        assert_eq!(app.site.text, "androidapp://c.d");

        // Nobody was asked yet.
        assert!(check_import(&found, &contents(&found.logins)).is_err());
        found.other_sites[1].confirmed = true;
        found.add_confirmed();
        assert!(found.other_sites.is_empty());
        assert_eq!(
            urls(&found.logins[2]),
            ["https://example.com/", "https://example.net/"]
        );
        assert_eq!(urls(&found.logins[3]), one);
        check_import(&found, &contents(&found.logins)).unwrap();
    }

    #[test]
    fn each_other_website_is_asked_about_once() {
        let text = "login_uri,login_password\n\
             \"https://a.test/,https://b.test/x,https://c.test/,https://b.test/y\",1\n\
             \"https://a.test/,https://b.test/z\",2\n";
        let mut found = import(text);
        let asked = found.other_sites.iter().map(|other| &*other.site.text);
        assert!(asked.eq(["b.test", "c.test", "b.test"]));
        found.other_sites[0].confirmed = true;
        found.add_confirmed();
        let urls = |login: &Login| -> Vec<String> {
            let addresses = login.addresses.iter();
            addresses.map(|address| address.url.clone()).collect()
        };
        assert_eq!(
            urls(&found.logins[0]),
            ["https://a.test/", "https://b.test/x", "https://b.test/y"]
        );
        assert_eq!(urls(&found.logins[1]), ["https://a.test/"]);
    }

    #[test]
    fn reports_far_too_long_addresses() {
        let long = "a".repeat(LONGEST_ADDRESS);
        let found = import(&format!(
            "login_uri,password\na.test,1\na.test/{long},2\n\"a.test,b.test/{long}\",3\n"
        ));
        assert_eq!((found.unreadable_rows, found.logins.len()), (vec![3, 4], 1));
    }

    #[test]
    fn leaves_out_addresses_that_cannot_be_read() {
        let found = import(
            "login_uri,login_username,login_password\n\
             https://a.test,a,1\n\
             http://b\t.test,b,2\n\
             \"https://a.test,http://b.test\u{1},https://c.test\",c,3\n\
             \"https://a.test\u{1},https://c.test\",d,4\n\
             http://a\u{7f}.test,,\n",
        );
        assert_eq!(found.unreadable_addresses, 2);
        // There is no first website in one, and nothing at all in the other.
        assert_eq!(found.unreadable_rows, [5, 6]);
        let urls = |login: &Login| -> Vec<String> {
            let addresses = login.addresses.iter();
            addresses.map(|address| address.url.clone()).collect()
        };
        assert_eq!(urls(&found.logins[0]), ["https://a.test"]);
        assert!(urls(&found.logins[1]).is_empty());
        assert_eq!(found.logins[1].password.reveal(), "2");
        assert_eq!(urls(&found.logins[2]), ["https://a.test"]);
        let [other] = &found.other_sites[..] else {
            panic!("{:?}", found.other_sites);
        };
        assert_eq!(other.addresses[0].url, "https://c.test");
    }

    #[test]
    fn never_stays_never() {
        let mut one = login(
            "A",
            &["https://example.com/", "https://example.org/"],
            "",
            "1",
            "",
        );
        one.addresses[1].matching = Matching::Never;
        let found = import_csv(&export_csv(&contents(&[one])).csv).unwrap();
        for login in &found.logins {
            assert_eq!(fit(login, "https://example.org"), Fit::No);
        }

        // One without another address, and one that ruled out an address that it also has.
        let mut only = login("B", &["https://example.org/"], "", "2", "");
        only.addresses[0].matching = Matching::Never;
        let mut both = login(
            "C",
            &["https://a.example.org/", "https://example.org/"],
            "",
            "3",
            "",
        );
        both.addresses[1].matching = Matching::Never;
        let export = export_csv(&contents(&[only, both]));
        let expected = [
            "https://example.org/ (B)",
            "https://a.example.org/ (C)",
            "https://example.org/ (C)",
        ];
        assert_eq!(export.never_left_out, expected);
        let found = import_csv(&export.csv).unwrap();
        assert_eq!(
            found.logins,
            [login("B", &[], "", "2", ""), login("C", &[], "", "3", "")]
        );
    }

    #[test]
    fn completes_only_hosts() {
        assert_eq!(address("a.test/login").url, "https://a.test/login");
        assert_eq!(address("a.test:80?b:c").url, "https://a.test:80?b:c");
        for other in [
            "http://a.test",
            "none",
            "about:blank",
            "not a.site",
            "file:///a.b",
            "mailto:me@evil.test",
            "me@evil.test",
            "evil.test/@me",
            "tel:1.2",
            "a.b:c.d",
            "javascript:a.b",
        ] {
            assert_eq!(address(other).url, other);
        }
    }

    #[test]
    fn refuses_other_and_huge_files() {
        let wide = [b"url,username,password\n".to_vec(), vec![b','; MOST_COMMAS]].concat();
        let long = "url,password\n".to_owned() + &"a.test,1\n".repeat(MOST_ROWS + 1);
        let many = format!(
            "login_uri,password\n\"{}\",1\n",
            "a.test,".repeat(MOST_ADDRESSES + 1)
        );
        let utf_16 = b"\xff\xfeu\0r\0l\0,\0p\0a\0s\0s\0w\0o\0r\0d\0";
        for data in [
            &b""[..],
            b"\n\n",
            b"https://a.test/,me,1\n",
            b"name,url\nA,https://a.test/\n",
            b"\"url,password\na.test,1\n",
            utf_16,
            &wide,
            long.as_bytes(),
            many.as_bytes(),
            &vec![b'a'; MOST_BYTES + 1],
        ] {
            assert!(matches!(import_csv(data), Err(Error::Refused(_))));
        }
        let most = long.strip_suffix("a.test,1\n").unwrap();
        assert_eq!(import(most).duplicates, MOST_ROWS - 1);
    }

    #[test]
    fn missing_or_changed_logins_fail_the_check() {
        let url = "https://a.test/";
        let logins = [
            login("A", &[url], "me", "1", "hi"),
            login("B", &[url], "me", "2", ""),
        ];
        let check = |logins: &[Login], stored: &Contents| {
            let logins = logins.to_vec();
            check_import(
                &Import {
                    logins,
                    ..Import::default()
                },
                stored,
            )
        };
        let mut more = logins.to_vec();
        more.insert(0, login("C", &[], "", "3", ""));
        check(&logins, &contents(&more)).unwrap();
        assert!(check(&logins, &contents(&logins[..1])).is_err());
        assert!(check(&logins, &contents(&[])).is_err());
        for changed in [
            login("a", &[url], "me", "1", "hi"),
            login("A", &["https://a.test"], "me", "1", "hi"),
            login("A", &[], "me", "1", "hi"),
            login("A", &[url], "Me", "1", "hi"),
            login("A", &[url], "me", "1 ", "hi"),
            login("A", &[url], "me", "1", ""),
        ] {
            let stored = contents(&[changed, logins[1].clone()]);
            assert!(check(&logins, &stored).is_err());
        }
    }

    #[test]
    fn a_file_that_was_read_in_part_fails_the_check() {
        for text in [
            // A wrong quote, a row with too few fields, and nothing at all.
            "url,password\na.test,1\nb.test,\"2\n",
            "url,password\na.test,1\nb.test\n",
            "url,password\n",
        ] {
            let found = import(text);
            let stored = contents(&found.logins);
            assert!(matches!(
                check_import(&found, &stored),
                Err(Error::Refused(_))
            ));
        }
    }

    proptest! {
        #[test]
        fn any_text_survives(
            name: String, path in "\\PC*", username: String,
            password in "[a,\"\r\n]{0,9}|.*", note in "[a,\"\r\n]{0,9}|.*",
        ) {
            let url = format!("https://a.test/{path}");
            let logins = [login(&name, &[&url], &username, &password, &note)];
            let export = export_csv(&contents(&logins));
            prop_assert_eq!(import_csv(&export.csv).unwrap().logins, logins);
        }

        #[test]
        fn random_files_never_panic(data: Vec<u8>, text in "[a.,:/\"\r\n]{0,200}") {
            let _ = import_csv(&data);
            for title in ["url,username,password\n", "login_uri,password\n"] {
                let _ = import_csv(&[title.as_bytes(), &data].concat());
                let _ = import_csv(&[title, &text].concat().into_bytes());
            }
        }

        #[test]
        fn every_row_is_accounted_for(rows in prop::collection::vec("[ab,]{1,8}", 0..20)) {
            let found = import(&format!("url,password\n{}", rows.join("\n")));
            let count = found.logins.len() + found.duplicates + found.unreadable_rows.len();
            prop_assert_eq!(count, rows.len());
        }
    }
}
