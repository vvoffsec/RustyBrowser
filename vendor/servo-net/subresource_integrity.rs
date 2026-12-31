/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::iter::Filter;
use std::str::Split;
use std::sync::LazyLock;

use base64::Engine;
use net_traits::response::{Response, ResponseType};
use regex::Regex;
use sha2::digest::DynDigest;
use sha2::{Sha256, Sha384, Sha512};

type StaticCharVec = &'static [char];
/// A "space character" according to:
///
/// <https://html.spec.whatwg.org/multipage/#space-character>
static HTML_SPACE_CHARACTERS: StaticCharVec =
    &['\u{0020}', '\u{0009}', '\u{000a}', '\u{000c}', '\u{000d}'];

#[derive(Clone, Copy, Debug, PartialEq, PartialOrd)]
/// The algorithm used. The order is specified <https://w3c.github.io/webappsec-subresource-integrity>
pub enum Algorithm {
    Sha256 = 1,
    Sha384 = 2,
    Sha512 = 3,
}

impl TryFrom<&str> for Algorithm {
    /// Any error means that it is unsuported.
    type Error = ();

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        match value {
            "sha256" => Ok(Algorithm::Sha256),
            "sha384" => Ok(Algorithm::Sha384),
            "sha512" => Ok(Algorithm::Sha512),
            _ => Err(()),
        }
    }
}

#[derive(Clone, Debug)]
pub struct SriEntry<'a> {
    pub algorithm: Algorithm,
    pub val: &'a str,
    // TODO : Current version of spec does not define any option.
    // Can be refactored into appropriate datastructure when future
    // spec has more details.
    pub opt: Option<&'a str>,
}

impl<'a> SriEntry<'a> {
    pub fn new(algorithm: Algorithm, val: &'a str, opt: Option<&'a str>) -> SriEntry<'a> {
        SriEntry {
            algorithm,
            val,
            opt,
        }
    }
}

static BASE64_GRAMMAR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9+/_-]+={0,2}$").unwrap());

fn parse_token<'a>(token: &'a str) -> Option<SriEntry<'a>> {
    // Step 2.1. Let expression-and-options be the result of splitting item on U+003F (?).
    let mut expression_and_option = token.split('?');

    // Step 2.2. Let algorithm-expression be expression-and-options[0].
    let algorithm_expression = expression_and_option.next()?;

    // Step 2.4. Let algorithm-and-value be the result of splitting algorithm-expression on U+002D (-).
    let mut algorithm_and_value = algorithm_expression.split('-');

    // Step 2.5. Let algorithm be algorithm-and-value[0].
    let algorithm = algorithm_and_value.next()?;

    // Step 2.6. If algorithm is not a valid SRI hash algorithm token, then continue.
    let algorithm = algorithm.try_into().ok()?;

    // Step 2.3. Let base64-value be the empty string.
    // Step 2.7. If algorithm-and-value[1] exists, set base64-value to algorithm-and-value[1].
    let digest = algorithm_and_value
        .next()
        // check if digest follows the base64 grammar defined by CSP spec
        .filter(|value| BASE64_GRAMMAR.is_match(value))?;

    let opt = expression_and_option.next();
    Some(SriEntry::new(algorithm, digest, opt))
}

/// <https://w3c.github.io/webappsec-subresource-integrity/#parse-metadata>
pub fn parsed_metadata<'a>(integrity_metadata: &'a str) -> Vec<SriEntry<'a>> {
    // https://w3c.github.io/webappsec-csp/#grammardef-base64-value

    // Step 1. Let result be the empty set.
    let mut result = vec![];

    // Step 2. For each item returned by splitting metadata on spaces:
    let tokens = split_html_space_chars(integrity_metadata);
    for token in tokens {
        // Step 2.8. Let metadata be the ordered map «["alg" → algorithm, "val" → base64-value]».
        // Step 2.9. Append metadata to result.
        let Some(sri) = parse_token(token) else {
            continue;
        };
        result.push(sri);
    }

    result
}

/// The hashes that [`IntegrityCheck`] looks at, and nothing else. Others read what they get here,
/// because their own parsers find hashes in words that the check ignores.
pub(crate) fn enforced_metadata(integrity_metadata: &str) -> String {
    let hashes = parsed_metadata(integrity_metadata).into_iter().map(|entry| {
        let algorithm = match entry.algorithm {
            Algorithm::Sha256 => "sha256",
            Algorithm::Sha384 => "sha384",
            Algorithm::Sha512 => "sha512",
        };
        format!("{algorithm}-{}", entry.val)
    });
    hashes.collect::<Vec<_>>().join(" ")
}

/// <https://w3c.github.io/webappsec-subresource-integrity/#get-the-strongest-metadata>
pub fn get_strongest_metadata<'a>(integrity_metadata_list: Vec<SriEntry<'a>>) -> Vec<SriEntry<'a>> {
    let mut result: Vec<SriEntry> = vec![integrity_metadata_list[0].clone()];
    let mut current_algorithm = result[0].algorithm;

    for integrity_metadata in integrity_metadata_list.into_iter().skip(1) {
        let prioritized_hash = if integrity_metadata.algorithm < current_algorithm {
            Some(current_algorithm)
        } else if integrity_metadata.algorithm > current_algorithm {
            Some(integrity_metadata.algorithm)
        } else {
            None
        };

        if prioritized_hash.is_none() {
            result.push(integrity_metadata);
        } else if let Some(algorithm) = prioritized_hash &&
            algorithm != current_algorithm
        {
            result = vec![integrity_metadata];
            current_algorithm = algorithm;
        }
    }

    result
}

/// <https://w3c.github.io/webappsec-subresource-integrity/#is-response-eligible>
pub(crate) fn is_eligible_for_integrity_validation(response: &Response) -> bool {
    matches!(
        response.response_type,
        ResponseType::Basic | ResponseType::Default | ResponseType::Cors
    )
}

/// Hashes a body while it arrives, because the cache doesn't always keep it.
/// <https://w3c.github.io/webappsec-subresource-integrity/#does-response-match-metadatalist>
pub(crate) struct IntegrityCheck<'a> {
    metadata: Vec<SriEntry<'a>>,
    hasher: Box<dyn DynDigest + Send>,
}

impl<'a> IntegrityCheck<'a> {
    /// Returns None if this names no valid hash, because then every body is right.
    pub(crate) fn new(integrity_metadata: &'a str) -> Option<Self> {
        let metadata = parsed_metadata(integrity_metadata);
        if metadata.is_empty() {
            return None;
        }
        let metadata = get_strongest_metadata(metadata);
        let hasher: Box<dyn DynDigest + Send> = match metadata[0].algorithm {
            Algorithm::Sha256 => Box::new(Sha256::default()),
            Algorithm::Sha384 => Box::new(Sha384::default()),
            Algorithm::Sha512 => Box::new(Sha512::default()),
        };
        Some(Self { metadata, hasher })
    }

    pub(crate) fn update(&mut self, bytes: &[u8]) {
        self.hasher.update(bytes);
    }

    pub(crate) fn is_valid(self) -> bool {
        let hash = base64::engine::general_purpose::STANDARD.encode(self.hasher.finalize());
        self.metadata.iter().any(|entry| entry.val == hash)
    }
}

pub fn split_html_space_chars(s: &str) -> Filter<Split<'_, StaticCharVec>, fn(&&str) -> bool> {
    fn not_empty(&split: &&str) -> bool {
        !split.is_empty()
    }
    s.split(HTML_SPACE_CHARACTERS)
        .filter(not_empty as fn(&&str) -> bool)
}
