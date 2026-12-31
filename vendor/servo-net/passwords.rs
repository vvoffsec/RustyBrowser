/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The names and passwords for servers that ask for them with status 401. Pages don't get to know
//! them, so they are never part of an address that a page can read, and nothing is written to disk.

use std::collections::HashMap;

use content_security_policy::percent_encoding::percent_decode_str;
use headers::authorization::Credentials;
use headers::{Authorization, HeaderMap};
use http::HeaderValue;
use http::header::WWW_AUTHENTICATE;
use servo_url::{ImmutableOrigin, ServoUrl};

use crate::http_cache::CachePartition;

/// The sign-ins of one run of the browser. They are kept apart like the answers in the web cache, so
/// a frame or a page of another site doesn't make use of them.
#[derive(Default)]
pub struct Passwords(HashMap<CachePartition, Vec<SignIn>>);

struct SignIn {
    origin: ImmutableOrigin,
    /// What the server wrote when it asked. A server can have several areas.
    challenge: HeaderValue,
    /// The value for the `Authorization` header.
    answer: HeaderValue,
}

impl Passwords {
    /// For each partition. The oldest go first.
    const MOST: usize = 50;

    fn of(
        &self,
        partition: &Option<CachePartition>,
        origin: &ImmutableOrigin,
    ) -> impl Iterator<Item = &SignIn> {
        // Without a partition, a request shares nothing, as in the cache.
        let all = partition
            .as_ref()
            .and_then(|partition| self.0.get(partition));
        let newest_first = all.into_iter().flatten().rev();
        newest_first.filter(move |it| it.origin == *origin)
    }

    /// What this server most likely wants to see, before it has asked.
    pub(crate) fn newest(
        &self,
        partition: &Option<CachePartition>,
        origin: &ImmutableOrigin,
    ) -> Option<HeaderValue> {
        self.of(partition, origin)
            .next()
            .map(|it| it.answer.clone())
    }

    pub(crate) fn for_challenge(
        &self,
        partition: &Option<CachePartition>,
        origin: &ImmutableOrigin,
        challenge: &HeaderValue,
    ) -> Option<HeaderValue> {
        self.of(partition, origin)
            .find(|it| it.challenge == challenge)
            .map(|it| it.answer.clone())
    }

    /// The server doesn't take this answer any more, perhaps because the person has signed out.
    pub(crate) fn forget(
        &mut self,
        partition: &Option<CachePartition>,
        origin: &ImmutableOrigin,
        challenge: &HeaderValue,
        answer: &HeaderValue,
    ) {
        let all = (partition.as_ref()).and_then(|partition| self.0.get_mut(partition));
        if let Some(all) = all {
            all.retain(|it| {
                it.origin != *origin || it.challenge != challenge || it.answer != answer
            });
        }
    }

    /// The server has let someone in with `answer`.
    pub(crate) fn remember(
        &mut self,
        partition: Option<CachePartition>,
        origin: ImmutableOrigin,
        challenge: HeaderValue,
        answer: HeaderValue,
    ) {
        let Some(partition) = partition else { return };
        let all = self.0.entry(partition).or_default();
        all.retain(|it| it.origin != origin || it.challenge != challenge);
        if all.len() == Self::MOST {
            all.remove(0);
        }
        all.push(SignIn {
            origin,
            challenge,
            answer,
        });
    }
}

/// How the server asks for a name and a password, if it does so in the way that is known here.
pub(crate) fn challenge(headers: &HeaderMap) -> Option<HeaderValue> {
    let is_basic = |value: &&HeaderValue| {
        value.as_bytes().split(|byte| *byte == b',').any(|part| {
            let mut words = part.trim_ascii().split(|byte| *byte == b' ');
            words
                .next()
                .is_some_and(|word| word.eq_ignore_ascii_case(b"basic"))
        })
    };
    let mut all = headers.get_all(WWW_AUTHENTICATE).iter();
    all.find(is_basic).cloned()
}

/// The value for the `Authorization` header.
pub(crate) fn answer(name: &str, password: &str) -> HeaderValue {
    Authorization::basic(name, password).0.encode()
}

/// The answer that an address brings along.
pub(crate) fn from_address(url: &ServoUrl) -> Option<HeaderValue> {
    if url.username().is_empty() && url.password().is_none() {
        return None;
    }
    let read = |text| percent_decode_str(text).decode_utf8_lossy();
    Some(answer(
        &read(url.username()),
        &read(url.password().unwrap_or_default()),
    ))
}

pub fn remove_from_address(url: &mut ServoUrl) {
    // It fails for addresses that can't have any.
    let _ = url.as_mut_url().set_username("");
    let _ = url.as_mut_url().set_password(None);
}
