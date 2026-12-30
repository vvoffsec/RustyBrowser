/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};

use log::warn;
use servo_base::generic_channel::GenericCallback;
use servo_base::id::BroadcastChannelRouterId;
use servo_constellation_traits::BroadcastChannelMsg;
use servo_url::ImmutableOrigin;

/// How much room the names of a page's or worker's broadcast channels can take, in bytes. Each
/// name counts for `WEIGHT_OF_NAME` more.
const MOST_NAMES: usize = 100_000;
const WEIGHT_OF_NAME: usize = 100;

#[derive(Default)]
pub(crate) struct BroadcastChannels {
    routers: HashMap<BroadcastChannelRouterId, Router>,

    /// A map of origin to a map of channel name to a list of relevant routers.
    channels: HashMap<ImmutableOrigin, HashMap<String, Vec<BroadcastChannelRouterId>>>,
}

struct Router {
    callback: GenericCallback<BroadcastChannelMsg>,
    origin: ImmutableOrigin,
    names: HashSet<String>,
}

impl BroadcastChannels {
    /// Add a new broadcast router.
    pub fn new_broadcast_channel_router(
        &mut self,
        router_id: BroadcastChannelRouterId,
        callback: GenericCallback<BroadcastChannelMsg>,
        origin: ImmutableOrigin,
    ) {
        let router = Router {
            callback,
            origin,
            names: HashSet::new(),
        };
        if self.routers.insert(router_id, router).is_some() {
            warn!("Multiple attempts to add BroadcastChannel router.");
        }
    }

    /// Remove a broadcast router.
    pub fn remove_broadcast_channel_router(&mut self, router_id: BroadcastChannelRouterId) {
        let Some(router) = self.routers.remove(&router_id) else {
            return warn!("Attempt to remove unknown BroadcastChannel router.");
        };
        for name in router.names {
            self.leave_channel(router_id, &router.origin, name);
        }
    }

    /// Note a new channel-name relevant to a given broadcast router.
    pub fn new_broadcast_channel_name_in_router(
        &mut self,
        router_id: BroadcastChannelRouterId,
        channel_name: String,
    ) {
        let Some(router) = self.routers.get_mut(&router_id) else {
            return warn!("Attempt to add a channel name to an unknown router.");
        };
        let size = |name: &String| name.len() + WEIGHT_OF_NAME;
        let taken: usize = router.names.iter().map(size).sum();
        if taken + size(&channel_name) > MOST_NAMES {
            return warn!("A page has too many broadcast channels, or their names are too long.");
        }
        // Otherwise the page would get everything twice.
        if router.names.insert(channel_name.clone()) {
            let channels = self.channels.entry(router.origin.clone()).or_default();
            channels.entry(channel_name).or_default().push(router_id);
        }
    }

    /// Remove a channel-name for a given broadcast router.
    pub fn remove_broadcast_channel_name_in_router(
        &mut self,
        router_id: BroadcastChannelRouterId,
        channel_name: String,
    ) {
        if let Some(router) = self.routers.get_mut(&router_id)
            && router.names.remove(&channel_name)
        {
            let origin = router.origin.clone();
            self.leave_channel(router_id, &origin, channel_name);
        }
    }

    fn leave_channel(
        &mut self,
        router_id: BroadcastChannelRouterId,
        origin: &ImmutableOrigin,
        name: String,
    ) {
        let Some(channels) = self.channels.get_mut(origin) else {
            return;
        };
        if let Entry::Occupied(mut routers) = channels.entry(name) {
            routers.get_mut().retain(|router| *router != router_id);
            if routers.get().is_empty() {
                routers.remove();
            }
        }
        if channels.is_empty() {
            self.channels.remove(origin);
        }
    }

    /// Finds who gets a message, besides its sender.
    pub fn receivers(
        &self,
        router_id: BroadcastChannelRouterId,
        message: &BroadcastChannelMsg,
    ) -> Vec<GenericCallback<BroadcastChannelMsg>> {
        self.channels
            .get(&message.origin)
            .and_then(|channels| channels.get(&message.channel_name))
            .into_iter()
            .flatten()
            // Broadcasting locally is done at the point of sending.
            .filter(|router| **router != router_id)
            .filter_map(|router| Some(self.routers.get(router)?.callback.clone()))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;
    use std::time::{Duration, Instant};

    use servo_base::id::{Index, PipelineNamespaceId};
    use servo_url::ServoUrl;

    use super::*;

    fn id(number: u32) -> BroadcastChannelRouterId {
        BroadcastChannelRouterId {
            namespace_id: PipelineNamespaceId(1),
            index: Index(NonZeroU32::new(number).unwrap(), std::marker::PhantomData),
        }
    }

    fn origin(address: &str) -> ImmutableOrigin {
        ServoUrl::parse(address).unwrap().origin()
    }

    fn channels(routers: std::ops::RangeInclusive<u32>) -> BroadcastChannels {
        let mut channels = BroadcastChannels::default();
        for number in routers {
            let callback = GenericCallback::new(|_| {}).unwrap();
            channels.new_broadcast_channel_router(
                id(number),
                callback,
                origin("https://a.example"),
            );
        }
        channels
    }

    impl BroadcastChannels {
        fn count(&self, address: &str, name: &str) -> usize {
            let message = BroadcastChannelMsg {
                origin: origin(address),
                channel_name: name.to_owned(),
                data: Default::default(),
            };
            self.receivers(id(1), &message).len()
        }
    }

    #[test]
    fn nothing_is_left_of_closed_channels_and_pages() {
        let mut channels = channels(1..=3);
        for number in 1..=3 {
            for name in ["one", "two"] {
                // The second time doesn't count.
                for _ in 0..2 {
                    channels.new_broadcast_channel_name_in_router(id(number), name.to_owned());
                }
            }
        }
        assert_eq!(channels.count("https://a.example", "one"), 2);
        assert_eq!(channels.count("https://b.example", "one"), 0);

        // A page can close without closing its channels first.
        channels.remove_broadcast_channel_router(id(2));
        assert_eq!(channels.count("https://a.example", "one"), 1);
        channels.remove_broadcast_channel_name_in_router(id(3), "one".to_owned());
        assert_eq!(channels.count("https://a.example", "one"), 0);
        assert_eq!(channels.count("https://a.example", "two"), 1);

        for number in [1, 3] {
            channels.remove_broadcast_channel_name_in_router(id(number), "one".to_owned());
            channels.remove_broadcast_channel_name_in_router(id(number), "two".to_owned());
        }
        assert!(channels.channels.is_empty());
        channels.new_broadcast_channel_name_in_router(id(1), "one".to_owned());
        channels.remove_broadcast_channel_router(id(1));
        assert!(channels.channels.is_empty());
        // One that is unknown can't have any.
        channels.new_broadcast_channel_name_in_router(id(1), "one".to_owned());
        assert!(channels.channels.is_empty());
    }

    #[test]
    fn names_have_a_limit() {
        let mut channels = channels(1..=2);
        let long = "x".repeat(MOST_NAMES - WEIGHT_OF_NAME);
        channels.new_broadcast_channel_name_in_router(id(2), long.clone() + "x");
        assert!(channels.channels.is_empty());
        channels.new_broadcast_channel_name_in_router(id(2), long.clone());
        channels.new_broadcast_channel_name_in_router(id(2), String::new());
        assert_eq!(channels.count("https://a.example", &long), 1);
        assert_eq!(channels.count("https://a.example", ""), 0);
        // Closing one makes room.
        channels.remove_broadcast_channel_name_in_router(id(2), long);
        channels.new_broadcast_channel_name_in_router(id(2), String::new());
        assert_eq!(channels.count("https://a.example", ""), 1);
    }

    #[test]
    fn closing_a_page_does_not_go_through_the_names_of_others() {
        let mut channels = channels(1..=500);
        for number in 1..=500 {
            for name in 0..900 {
                let name = format!("{number} {name}");
                channels.new_broadcast_channel_name_in_router(id(number), name);
            }
        }
        let callback = GenericCallback::new(|_| {}).unwrap();
        let start = Instant::now();
        for number in 501..=1500 {
            let origin = origin("https://a.example");
            channels.new_broadcast_channel_router(id(number), callback.clone(), origin);
            channels.new_broadcast_channel_name_in_router(id(number), "name".to_owned());
            channels.remove_broadcast_channel_router(id(number));
        }
        let time = start.elapsed();
        println!("{time:?} for 1000 pages");
        assert!(time < Duration::from_secs(1), "{time:?}");
    }
}
