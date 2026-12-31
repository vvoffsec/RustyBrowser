/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! A limit for what all pages of a frame need together.

use api::PipelineId;
use crate::internal_types::FastHashMap;
use crate::spatial_tree::SpatialTree;

/// One half is for whoever asks first. The other half is divided, so that a page can't use up
/// everything for the pages around it or beside it: each page has one half of its part for itself,
/// and its frames share the rest evenly. A page without frames has all of it.
pub struct SharedLimit {
    /// What is left of the first half
    for_all: i64,
    /// What is left for each page
    parts: FastHashMap<PipelineId, i64>,
    /// The page that is drawn now, and whether it uses the first half
    pub page: PipelineId,
    uses_first_half: bool,
}

impl SharedLimit {
    pub fn new(most: i64, tree: &SpatialTree) -> Self {
        let mut pages = Vec::new();
        let mut frames: FastHashMap<PipelineId, i64> = FastHashMap::default();
        tree.visit_nodes(|_, node| {
            if frames.contains_key(&node.pipeline_id) {
                return;
            }
            let parent = node.parent.map(|parent| tree.get_spatial_node(parent).pipeline_id);
            if let Some(parent) = parent {
                *frames.get_mut(&parent).unwrap() += 1;
            }
            frames.insert(node.pipeline_id, 0);
            pages.push((node.pipeline_id, parent));
        });

        let mut parts = FastHashMap::default();
        let mut for_frames: FastHashMap<PipelineId, i64> = FastHashMap::default();
        for (page, parent) in pages {
            let whole = parent.map_or(most / 2, |parent| for_frames[&parent] / frames[&parent]);
            let own = match page {
                // These are the browser's own, around the page of the tab.
                PipelineId(0, _) => 0,
                _ if frames[&page] == 0 => whole,
                _ => whole / 2,
            };
            parts.insert(page, own);
            for_frames.insert(page, whole - own);
        }
        SharedLimit {
            for_all: most / 2,
            parts,
            page: PipelineId::dummy(),
            uses_first_half: true,
        }
    }

    /// Whether the page can have this much more
    pub fn has_room(&mut self, amount: i64) -> bool {
        self.uses_first_half = self.for_all >= amount;
        self.uses_first_half || self.parts.get(&self.page).is_some_and(|own| *own >= amount)
    }

    /// Counts what the page uses
    pub fn count(&mut self, amount: i64) {
        if self.uses_first_half {
            self.for_all -= amount;
        } else if let Some(own) = self.parts.get_mut(&self.page) {
            *own -= amount;
        }
    }
}
