/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Tokens that keep files and blobs alive while something still loads them.
//!
//! A token travels between processes together with a channel for renewing and ending it. For a
//! page process that's a channel to its checkpoint, which asks here. All checkpoints share this
//! thread, so it never sends to a page itself.
//!
//! The network code relies on nobody renewing a token of a file that is gone, so it's never asked
//! to. It's asked for a new token instead, because it ends the token of a load by itself when the
//! load is done. It only gives out new ones while the file has an address. After that, the newest
//! token that is still there is shared, and ends when everyone who has it is done.

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap};
use std::io::ErrorKind;
use std::thread;

use log::warn;
use net_traits::filemanager_thread::{FileManagerThreadMsg, GetTokenForFileReply};
use net_traits::{CoreResourceMsg, CoreResourceThread};
use servo_base::generic_channel::{self, ReceiveError, SendError};
use uuid::Uuid;

/// Starts the thread that looks after the tokens. It answers three messages, and refuses others.
pub(crate) fn start(network: CoreResourceThread) -> Result<CoreResourceThread, SendError> {
    let (sender, receiver) =
        generic_channel::channel::<CoreResourceMsg>().ok_or(SendError::Disconnected)?;
    let mut tokens = BlobTokens {
        network,
        own_channel: sender.clone(),
        given_out: 0,
        of_file: HashMap::new(),
        holders: HashMap::new(),
    };
    thread::Builder::new()
        .name("BlobTokens".to_owned())
        .spawn(move || {
            loop {
                match receiver.recv() {
                    Ok(message) => tokens.handle(message),
                    Err(ReceiveError::Disconnected) => return,
                    // Unlike a message that can't be read, other errors would come again and again.
                    Err(ReceiveError::Io(error)) if error.kind() != ErrorKind::InvalidData => {
                        warn!("The channel for blob tokens is broken: {error}");
                        return;
                    }
                    Err(error) => warn!("Bad message on the channel for blob tokens: {error}"),
                }
            }
        })?;
    Ok(sender)
}

struct BlobTokens {
    network: CoreResourceThread,
    own_channel: CoreResourceThread,
    given_out: u64,
    /// The tokens of each file by their numbers, the newest last.
    of_file: HashMap<Uuid, BTreeMap<u64, Uuid>>,
    /// The number of each token of a file, and how many holders it has.
    holders: HashMap<(Uuid, Uuid), (u64, usize)>,
}

impl BlobTokens {
    fn handle(&mut self, message: CoreResourceMsg) {
        match message {
            CoreResourceMsg::ToFileManager(FileManagerThreadMsg::GetTokenForFile(file, answer)) => {
                let token = self.new_token(file);
                let _ = answer.send(GetTokenForFileReply {
                    token,
                    revoke_sender: self.own_channel.clone(),
                    refresh_sender: self.own_channel.clone(),
                });
            }
            CoreResourceMsg::RefreshTokenForFile(request) => {
                let file = request.blob_id;
                let token = self
                    .new_token(file)
                    .unwrap_or_else(|| self.share_token(file));
                let _ = request.new_token_sender.send(token);
            }
            CoreResourceMsg::RevokeTokenForFile(request) => {
                self.end_token(request.blob_id, request.token);
            }
            _ => warn!("Refused a message on the channel for blob tokens"),
        }
    }

    fn new_token(&mut self, file: Uuid) -> Option<Uuid> {
        let (sender, receiver) = generic_channel::channel()?;
        let question = FileManagerThreadMsg::GetTokenForFile(file, sender);
        self.network
            .send(CoreResourceMsg::ToFileManager(question))
            .ok()?;
        let token = receiver.recv().ok()?.token?;
        self.given_out += 1;
        let tokens = self.of_file.entry(file).or_default();
        tokens.insert(self.given_out, token);
        self.holders.insert((file, token), (self.given_out, 1));
        Some(token)
    }

    fn share_token(&mut self, file: Uuid) -> Uuid {
        let tokens = self.of_file.get(&file);
        let Some((_, token)) = tokens.and_then(|tokens| tokens.last_key_value()) else {
            // The other side needs an answer. This one won't give access to anything.
            return Uuid::new_v4();
        };
        if let Some((_, holders)) = self.holders.get_mut(&(file, *token)) {
            *holders += 1;
        }
        *token
    }

    fn end_token(&mut self, file: Uuid, token: Uuid) {
        let Entry::Occupied(mut holders) = self.holders.entry((file, token)) else {
            return;
        };
        holders.get_mut().1 -= 1;
        if holders.get().1 > 0 {
            return;
        }
        let (number, _) = holders.remove();
        if let Entry::Occupied(mut tokens) = self.of_file.entry(file) {
            tokens.get_mut().remove(&number);
            if tokens.get().is_empty() {
                tokens.remove();
            }
        }
        let end = FileManagerThreadMsg::RevokeTokenForFile(token, file);
        let _ = self.network.send(CoreResourceMsg::ToFileManager(end));
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{self, Receiver};

    use net_traits::{BlobTokenRefreshRequest, BlobTokenRevocationRequest};

    use super::*;

    fn refresh(channel: &CoreResourceThread, blob_id: Uuid) -> Uuid {
        let (new_token_sender, answer) = generic_channel::channel().unwrap();
        let request = BlobTokenRefreshRequest {
            blob_id,
            new_token_sender,
        };
        channel
            .send(CoreResourceMsg::RefreshTokenForFile(request))
            .unwrap();
        answer.recv().unwrap()
    }

    fn end(channel: &CoreResourceThread, blob_id: Uuid, token: Uuid) {
        let request = BlobTokenRevocationRequest { token, blob_id };
        channel
            .send(CoreResourceMsg::RevokeTokenForFile(request))
            .unwrap();
    }

    /// Network code that gives out tokens for a file as long as its address is valid. Returns what
    /// else it gets.
    fn network(is_valid: Arc<AtomicBool>) -> (CoreResourceThread, Receiver<FileManagerThreadMsg>) {
        let (sender, receiver) = generic_channel::channel().unwrap();
        let channel: CoreResourceThread = sender.clone();
        let (others, other_messages) = mpsc::channel();
        thread::spawn(move || {
            while let Ok(message) = receiver.recv() {
                match message {
                    CoreResourceMsg::ToFileManager(FileManagerThreadMsg::GetTokenForFile(
                        _,
                        answer,
                    )) => {
                        let _ = answer.send(GetTokenForFileReply {
                            token: is_valid.load(Ordering::SeqCst).then(Uuid::new_v4),
                            revoke_sender: channel.clone(),
                            refresh_sender: channel.clone(),
                        });
                    }
                    CoreResourceMsg::ToFileManager(message) => {
                        let _ = others.send(message);
                    }
                    _ => panic!("the network code can't deal with this message"),
                }
            }
        });
        (sender, other_messages)
    }

    fn get(channel: &CoreResourceThread, file: Uuid) -> Option<Uuid> {
        let (sender, answer) = generic_channel::channel().unwrap();
        let question = FileManagerThreadMsg::GetTokenForFile(file, sender);
        channel
            .send(CoreResourceMsg::ToFileManager(question))
            .unwrap();
        answer.recv().unwrap().token
    }

    #[test]
    fn each_load_has_a_token_of_its_own() {
        let is_valid = Arc::new(AtomicBool::new(true));
        let (network, _messages) = network(is_valid.clone());
        let channel = start(network).unwrap();
        let file = Uuid::new_v4();
        let first = get(&channel, file).unwrap();
        // The network code ends the token of a load by itself, so nobody else may have it.
        let second = refresh(&channel, file);
        assert_ne!(first, second);
        // There are no new ones after the address has ended. The newest is the least likely to
        // have been used.
        is_valid.store(false, Ordering::SeqCst);
        assert_eq!(refresh(&channel, file), second);
    }

    #[test]
    fn a_token_ends_with_its_last_holder() {
        let is_valid = Arc::new(AtomicBool::new(true));
        let (network, messages) = network(is_valid.clone());
        let channel = start(network).unwrap();
        let file = Uuid::new_v4();
        let token = get(&channel, file).unwrap();
        is_valid.store(false, Ordering::SeqCst);

        assert_eq!(refresh(&channel, file), token);
        end(&channel, file, Uuid::new_v4());
        end(&channel, file, token);
        assert_eq!(refresh(&channel, file), token);
        end(&channel, file, token);
        end(&channel, file, token);
        assert!(matches!(
            messages.recv().unwrap(),
            FileManagerThreadMsg::RevokeTokenForFile(ended, id) if ended == token && id == file
        ));

        // Nobody has a token now, so there's none to share.
        assert_ne!(refresh(&channel, file), token);
        end(&channel, file, token);
        let (sender, _receiver) = generic_channel::oneshot().unwrap();
        channel.send(CoreResourceMsg::Exit(sender)).unwrap();
        refresh(&channel, file);
        assert!(messages.try_recv().is_err());
    }
}
