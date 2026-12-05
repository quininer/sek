use crate::linkedlist::{ Id, LinkedList, NodePool };
use crate::store::Entry;

pub struct HistoryQueue {
    nodes: NodePool<Entry>,
    list: LinkedList<Entry>,
    capacity: usize,
}

impl HistoryQueue {
    pub fn new(capacity: usize) -> Self {
        Self {
            nodes: NodePool::default(),
            list: LinkedList::new(),
            capacity,
        }
    }

    pub fn push(&mut self, entry: Entry) {
        self.list.push(&mut self.nodes, entry);

        while self.nodes.len() > self.capacity {
            self.list.pop_front(&mut self.nodes);
        }
    }

    // Return prefix matches ordered newest-first, moving hits to the tail (most recently used)
    pub fn prefix_matches(&mut self, prefix: &str, limit: usize) -> Vec<Entry> {
        if limit == 0 {
            return Vec::new();
        }

        let mut ids: Vec<Id<Entry>> = Vec::new();
        let mut index = self.list.back();

        while let Some(id) = index {
            if self.nodes[id].command.starts_with(prefix) {
                ids.push(id);
                if ids.len() == limit {
                    break;
                }
            }
            index = self.list.prev_of(&self.nodes, id);
        }

        let mut matches = Vec::new();
        for id in ids {
            if let Some(entry) = self.list.touch(&mut self.nodes, id) {
                matches.push(entry.clone());
            }
        }
        matches
    }
}
