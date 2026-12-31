/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! A limit for what all pages of a frame need together.

use api::PipelineId;
use crate::internal_types::FastHashMap;
use crate::spatial_tree::SpatialTree;

/// One half is for whoever asks first. The other half is divided, so that a page can't use up
/// everything for the pages around it or beside it: each page has one half of its part for itself,
/// and its frames share the rest evenly.
pub struct SharedLimit {
    /// What is left of the first half
    for_all: i64,
    parts: FastHashMap<PipelineId, Part>,
    /// The page that is drawn now, and whether it uses the first half
    pub page: PipelineId,
    uses_first_half: bool,
}

/// What is left for a page and for its frames.
struct Part {
    parent: Option<PipelineId>,
    own: i64,
    for_frames: i64,
    for_each_frame: i64,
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

        let mut parts: FastHashMap<PipelineId, Part> = FastHashMap::default();
        for (page, parent) in pages {
            let whole = parent.map_or(most / 2, |parent| parts[&parent].for_each_frame);
            let own = match page {
                // These are the browser's own, around the page of the tab.
                PipelineId(0, _) => 0,
                _ if frames[&page] == 0 => whole,
                _ => whole / 2,
            };
            let for_frames = whole - own;
            let for_each_frame = for_frames / frames[&page].max(1);
            parts.insert(page, Part { parent, own, for_frames, for_each_frame });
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
        self.uses_first_half || self.has_own_room(amount)
    }

    fn has_own_room(&self, amount: i64) -> bool {
        let Some(part) = self.parts.get(&self.page) else {
            return false;
        };
        let mut around = std::iter::successors(part.parent, |page| self.parts[page].parent);
        part.own >= amount && around.all(|page| self.parts[&page].for_frames >= amount)
    }

    /// Counts what the page uses
    pub fn count(&mut self, amount: i64) {
        if self.uses_first_half {
            self.for_all -= amount;
            return;
        }
        let Some(part) = self.parts.get_mut(&self.page) else {
            return;
        };
        part.own -= amount;
        let mut parent = part.parent;
        while let Some(part) = parent.and_then(|page| self.parts.get_mut(&page)) {
            part.for_frames -= amount;
            parent = part.parent;
        }
    }
}
