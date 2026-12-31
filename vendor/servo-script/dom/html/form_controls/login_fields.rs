/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Decides which fields of a form belong to a login. It knows nothing of the page itself, so that it
//! can be tested alone.

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Kind {
    Password,
    /// Of type text, email or tel, which can all hold a user name.
    Text,
    Other,
}

/// What `autocomplete` says about a field, as far as it's about logins.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Hint {
    Username,
    Email,
    CurrentPassword,
    NewPassword,
    OneTimeCode,
}

impl Hint {
    /// The first one in the list. `off` isn't one: like other browsers, this ignores it for logins.
    pub(crate) fn in_list(autocomplete: &str) -> Option<Self> {
        autocomplete.split_ascii_whitespace().find_map(|token| {
            Some(match &*token.to_ascii_lowercase() {
                "username" => Self::Username,
                "email" => Self::Email,
                "current-password" => Self::CurrentPassword,
                "new-password" => Self::NewPassword,
                "one-time-code" => Self::OneTimeCode,
                _ => return None,
            })
        })
    }
}

pub(crate) struct Input {
    pub(crate) kind: Kind,
    pub(crate) hint: Option<Hint>,
    /// To fill it in: whether the person could write in it. To read it: whether it has a value.
    pub(crate) is_usable: bool,
}

/// The places of the two fields in the list that they were found in.
#[derive(Debug, PartialEq)]
pub(crate) struct LoginFields {
    pub(crate) username: Option<usize>,
    pub(crate) password: Option<usize>,
}

/// The places of the fields for a new password, and of the user name that belongs to them.
#[derive(Debug, PartialEq)]
pub(crate) struct NewPasswordFields {
    pub(crate) username: Option<usize>,
    pub(crate) passwords: Vec<usize>,
}

/// Where to fill in a login, in the inputs of one form in their order.
pub(crate) fn to_fill_in(inputs: &[Input]) -> LoginFields {
    let known = || passwords(inputs).filter(|(_, hint)| *hint != Some(Hint::NewPassword));
    let password = known()
        .find(|(_, hint)| *hint == Some(Hint::CurrentPassword))
        .or_else(|| known().next())
        .map(|(place, _)| place);
    let username = match password {
        Some(password) => username(inputs, password),
        // Many websites ask for the name on a page of its own. With a new password, it's a new name.
        None if passwords(inputs).next().is_none() => hinted(inputs, Hint::Username),
        None => None,
    };
    LoginFields { username, password }
}

/// Where a new password goes. Pages often want it twice, and before that sometimes the old one.
pub(crate) fn for_new_password(inputs: &[Input]) -> NewPasswordFields {
    let with = |wanted| {
        let places = passwords(inputs).filter(move |(_, hint)| *hint == wanted);
        places.map(|(place, _)| place).collect::<Vec<_>>()
    };
    let mut passwords = with(Some(Hint::NewPassword));
    if passwords.is_empty() {
        passwords = with(None);
        let knows_old = (inputs.iter())
            .any(|input| input.kind == Kind::Password && input.hint == Some(Hint::CurrentPassword));
        if !knows_old {
            passwords.drain(..passwords.len().saturating_sub(2));
        }
    }
    NewPasswordFields {
        username: (passwords.first()).and_then(|first| username(inputs, *first)),
        passwords,
    }
}

/// The login that is sent with a form. If the person changes the password, it's the new one, which
/// comes last. Without a password, it's only the user name, if the page says which field that is: the
/// next page may ask for the password.
pub(crate) fn to_read(inputs: &[Input]) -> LoginFields {
    let password = (for_new_password(inputs).passwords.pop())
        .or_else(|| passwords(inputs).last().map(|(place, _)| place));
    let name_alone = || {
        let mut names = [Hint::Username, Hint::Email].into_iter();
        names.find_map(|hint| hinted(inputs, hint).filter(|place| inputs[*place].is_usable))
    };
    LoginFields {
        username: match password {
            Some(password) => username(inputs, password),
            None => name_alone(),
        },
        password,
    }
}

fn passwords(inputs: &[Input]) -> impl Iterator<Item = (usize, Option<Hint>)> {
    (inputs.iter().enumerate())
        .filter(|(_, input)| input.kind == Kind::Password && input.is_usable)
        .filter(|(_, input)| input.hint != Some(Hint::OneTimeCode))
        .map(|(place, input)| (place, input.hint))
}

/// The user name that belongs to this password.
fn username(inputs: &[Input], password: usize) -> Option<usize> {
    let is_text = |input: &Input| input.kind == Kind::Text && input.is_usable;
    hinted(inputs, Hint::Username)
        .or_else(|| hinted(inputs, Hint::Email))
        .or_else(|| inputs[..password].iter().rposition(is_text))
}

/// Also finds one that can't be used, because no other one is the user name then.
fn hinted(inputs: &[Input], hint: Hint) -> Option<usize> {
    (inputs.iter()).position(|input| input.kind == Kind::Text && input.hint == Some(hint))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each word is a field: its kind, and its hint after a colon. In brackets, it can't be used.
    fn inputs(form: &str) -> Vec<Input> {
        let input = |word: &str| {
            let name = word.trim_matches(['(', ')']);
            let (kind, hint) = name.split_once(':').unwrap_or((name, ""));
            Input {
                kind: match kind {
                    "password" => Kind::Password,
                    "text" => Kind::Text,
                    _ => Kind::Other,
                },
                hint: Hint::in_list(hint),
                is_usable: name == word,
            }
        };
        form.split(' ').map(input).collect()
    }

    fn check(find: fn(&[Input]) -> LoginFields, cases: &[(&str, Option<usize>, Option<usize>)]) {
        for (form, username, password) in cases {
            let expected = LoginFields {
                username: *username,
                password: *password,
            };
            assert_eq!(find(&inputs(form)), expected, "{form}");
        }
    }

    #[test]
    fn a_hint_can_be_anywhere_in_the_list() {
        for (list, hint) in [
            (
                "section-a shipping\tUserName webauthn",
                Some(Hint::Username),
            ),
            ("Current-Password", Some(Hint::CurrentPassword)),
            ("off", None),
            ("usernames", None),
            ("", None),
        ] {
            assert_eq!(Hint::in_list(list), hint, "{list}");
        }
    }

    #[test]
    fn a_saved_login_goes_where_it_belongs() {
        check(
            to_fill_in,
            &[
                ("text password", Some(0), Some(1)),
                ("text text checkbox password text", Some(1), Some(3)),
                ("password text", None, Some(0)),
                // The page can say it better.
                ("text:username text password", Some(0), Some(2)),
                ("text:email text password", Some(0), Some(2)),
                ("text:email text:username password", Some(1), Some(2)),
                ("password password:current-password", None, Some(1)),
                ("password:new-password password", None, Some(1)),
                // Nobody can write in these.
                ("text (text) (password) password", Some(0), Some(3)),
                ("text (text:username) password", Some(1), Some(2)),
                // The name comes first.
                ("text:username", Some(0), None),
                ("text:username (password)", Some(0), None),
                // Not for a login that exists.
                ("text", None, None),
                ("text:email", None, None),
                ("other:username", None, None),
                (
                    "text:username password:new-password password:new-password",
                    None,
                    None,
                ),
                ("text password:one-time-code", None, None),
            ],
        );
    }

    #[test]
    fn a_new_password_goes_into_all_fields_for_it() {
        for (form, username, passwords) in [
            ("text:username password:new-password", Some(0), &[1][..]),
            (
                "text password:new-password password:new-password",
                Some(0),
                &[1, 2],
            ),
            (
                "password:current-password password:new-password password:new-password",
                None,
                &[1, 2],
            ),
            // The page says exactly which one it is.
            ("password:new-password password", None, &[0]),
            ("password password password:new-password", None, &[2]),
            // Without that, their number says it.
            ("text password", Some(0), &[1]),
            ("text password password", Some(0), &[1, 2]),
            ("text password password password", Some(0), &[2, 3]),
            ("password password password password", None, &[2, 3]),
            ("password:current-password password password", None, &[1, 2]),
            ("password password password:current-password", None, &[0, 1]),
            (
                "password:current-password password password password",
                None,
                &[1, 2, 3],
            ),
            (
                "(password:current-password) password password password",
                None,
                &[1, 2, 3],
            ),
            ("password password:one-time-code", None, &[0]),
            // Nobody can write in these.
            ("text (password:new-password) password", Some(0), &[2]),
            ("(password) password password", None, &[1, 2]),
            ("(text:username) password:new-password", Some(0), &[1]),
            // No new password belongs here.
            ("text password:current-password", None, &[]),
            ("text password:one-time-code", None, &[]),
            ("text (password)", None, &[]),
            ("text:username", None, &[]),
        ] {
            let expected = NewPasswordFields {
                username,
                passwords: passwords.to_vec(),
            };
            assert_eq!(for_new_password(&inputs(form)), expected, "{form}");
        }
    }

    /// Otherwise nobody would ever know a password that the browser made up.
    #[test]
    fn a_new_password_is_read_again() {
        for form in [
            "text password",
            "text password password",
            "text password password password",
            "text password password password:current-password",
            "text password:new-password",
            "text password:new-password password:new-password",
            "text password:current-password password password",
            "text password password:new-password password:current-password",
        ] {
            let inputs = inputs(form);
            let new = for_new_password(&inputs);
            let read = to_read(&inputs);
            let is_new = |password| new.passwords.contains(&password);
            assert!(read.password.is_some_and(is_new), "{form}");
            assert_eq!(read.username, new.username, "{form}");
        }
    }

    #[test]
    fn the_newest_password_is_read() {
        check(
            to_read,
            &[
                ("text password", Some(0), Some(1)),
                ("text password password", Some(0), Some(2)),
                ("text password password password", Some(0), Some(3)),
                (
                    "password:new-password password:current-password",
                    None,
                    Some(0),
                ),
                // The person didn't change it.
                (
                    "password:current-password (password:new-password)",
                    None,
                    Some(0),
                ),
                ("text password password:one-time-code", Some(0), Some(1)),
                ("text (password)", None, None),
                ("text", None, None),
                // The password may come on the next page.
                ("text:username", Some(0), None),
                ("text:email text (password)", Some(0), None),
                ("text:email text:username", Some(1), None),
                ("text:email (text:username)", Some(0), None),
                ("(text:username) (password)", None, None),
            ],
        );
    }
}
