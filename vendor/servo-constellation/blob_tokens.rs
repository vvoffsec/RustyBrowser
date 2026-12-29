/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Tokens that keep files and blobs alive while something still loads them.
//!
//! A token travels between processes together with a channel for renewing and ending it. This is
//! that channel, instead of a direct one to the network code. The network code relies on nobody
//! renewing a token of a file that is gone, so it's never asked to. Instead, the token that is
//! already there is shared, and ends when everyone who has it is done.

use std::collections::HashMap;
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
        holders: HashMap::new(),
    };
    thread::Builder::new()
        .name("BlobTokens".to_owned())
        .spawn(move || {
            loop {
                match receiver.recv() {
                    Ok(message) => tokens.handle(message),
                    Err(ReceiveError::Disconnected) => return,
                    Err(error) => warn!("Bad message on the channel for blob tokens: {error}"),
                }
            }
        })?;
    Ok(sender)
}

struct BlobTokens {
    network: CoreResourceThread,
    own_channel: CoreResourceThread,
    /// For each file, its tokens and how many holders each one has.
    holders: HashMap<Uuid, HashMap<Uuid, usize>>,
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
                let token = self.share_token(request.blob_id);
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
        *self
            .holders
            .entry(file)
            .or_default()
            .entry(token)
            .or_default() += 1;
        Some(token)
    }

    fn share_token(&mut self, file: Uuid) -> Uuid {
        match self
            .holders
            .get_mut(&file)
            .and_then(|tokens| tokens.iter_mut().next())
        {
            Some((token, holders)) => {
                *holders += 1;
                *token
            }
            // The other side needs an answer. This one won't give access to anything.
            None => Uuid::new_v4(),
        }
    }

    fn end_token(&mut self, file: Uuid, token: Uuid) {
        let Some(tokens) = self.holders.get_mut(&file) else {
            return;
        };
        let Some(holders) = tokens.get_mut(&token) else {
            return;
        };
        *holders -= 1;
        if *holders > 0 {
            return;
        }
        tokens.remove(&token);
        if tokens.is_empty() {
            self.holders.remove(&file);
        }
        let end = FileManagerThreadMsg::RevokeTokenForFile(token, file);
        let _ = self.network.send(CoreResourceMsg::ToFileManager(end));
    }
}

#[cfg(test)]
mod tests {
    use net_traits::{BlobTokenRefreshRequest, BlobTokenRevocationRequest};
    use servo_base::generic_channel::GenericReceiver;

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

    fn next(network: &GenericReceiver<CoreResourceMsg>) -> FileManagerThreadMsg {
        match network.recv().unwrap() {
            CoreResourceMsg::ToFileManager(message) => message,
            _ => panic!("the network code can't deal with this message"),
        }
    }

    #[test]
    fn a_token_ends_with_its_last_holder() {
        let (network_sender, network) = generic_channel::channel().unwrap();
        let channel = start(network_sender.clone()).unwrap();
        let (file, token) = (Uuid::new_v4(), Uuid::new_v4());

        let (sender, answer) = generic_channel::channel().unwrap();
        let question = FileManagerThreadMsg::GetTokenForFile(file, sender);
        channel
            .send(CoreResourceMsg::ToFileManager(question))
            .unwrap();
        let FileManagerThreadMsg::GetTokenForFile(asked, reply) = next(&network) else {
            panic!("expected a question about the file");
        };
        assert_eq!(asked, file);
        let _ = reply.send(GetTokenForFileReply {
            token: Some(token),
            revoke_sender: network_sender.clone(),
            refresh_sender: network_sender,
        });
        assert_eq!(answer.recv().unwrap().token, Some(token));

        assert_eq!(refresh(&channel, file), token);
        end(&channel, file, Uuid::new_v4());
        end(&channel, file, token);
        assert_eq!(refresh(&channel, file), token);
        end(&channel, file, token);
        end(&channel, file, token);
        assert!(matches!(
            next(&network),
            FileManagerThreadMsg::RevokeTokenForFile(ended, id) if ended == token && id == file
        ));

        // The network code never hears of tokens for files that it doesn't have.
        assert_ne!(refresh(&channel, file), token);
        end(&channel, file, token);
        let (sender, _receiver) = generic_channel::oneshot().unwrap();
        channel.send(CoreResourceMsg::Exit(sender)).unwrap();
        refresh(&channel, file);
        assert!(network.try_recv().is_err());
    }
}
