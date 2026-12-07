use std::{ collections::HashMap, sync::Arc };
use crate::linkedlist::{ Id, LinkedList, NodePool };

// Bounded LRU of commands started since daemon startup.
// Recency is updated only on StartExecute (via touch); queries never reorder.
pub struct HistoryQueue {
    nodes: NodePool<Arc<str>>,
    list: LinkedList<Arc<str>>,
    index: HashMap<Arc<str>, Id<Arc<str>>>,
    capacity: usize,
}

impl HistoryQueue {
    pub fn new(capacity: usize) -> Self {
        Self {
            nodes: NodePool::default(),
            list: LinkedList::new(),
            index: HashMap::new(),
            capacity,
        }
    }

    // Mark a command as most recently used, inserting it if unseen
    pub fn touch(&mut self, command: Arc<str>) {
        if let Some(&id) = self.index.get(&command) {
            if self.list.touch(&mut self.nodes, id).is_some() {
                return;
            }
            self.index.remove(&command);
        }

        let id = self.list.push(&mut self.nodes, Arc::clone(&command));
        self.index.insert(command, id);

        while self.nodes.len() > self.capacity {
            if let Some(evicted) = self.list.pop_front(&mut self.nodes) {
                self.index.remove(&evicted);
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        self.nodes.len() == 0
    }

    // The most recent commands with arguments, newest first. Mirrors the
    // training replay, which only observes commands with arguments, so the
    // context features see the same population at inference.
    pub fn recent_with_args(&self, limit: usize) -> Vec<&str> {
        let mut recent = Vec::new();
        if limit == 0 {
            return recent;
        }

        let mut index = self.list.back();
        while let Some(id) = index {
            let command = &self.nodes[id];
            if crate::stats::has_args(command) {
                recent.push(command);
                if recent.len() == limit {
                    break;
                }
            }
            index = self.list.prev_of(&self.nodes, id);
        }

        recent
    }

    // Return prefix matches ordered newest-first; argless commands are
    // excluded to stay consistent with the index, which never stores them
    pub fn prefix_matches<'a>(&'a self, prefix: &str, limit: usize) -> Vec<&'a str> {
        if limit == 0 {
            return Vec::new();
        }

        let mut matches: Vec<&str> = Vec::new();
        let mut index = self.list.back();

        while let Some(id) = index {
            if self.nodes[id].starts_with(prefix)
                && crate::stats::has_args(&self.nodes[id])
            {
                matches.push(&self.nodes[id]);
                if matches.len() == limit {
                    break;
                }
            }
            index = self.list.prev_of(&self.nodes, id);
        }

        matches
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn test_empty_prefix_returns_recent_commands() {
        let mut queue = HistoryQueue::new(8);
        queue.touch("alpha one".into());
        queue.touch("beta two".into());
        queue.touch("gamma three".into());
        // argless commands never enter suggestions
        queue.touch("ls".into());

        assert_eq!(queue.prefix_matches("", 10),
            vec!["gamma three", "beta two", "alpha one"]);
    }
}