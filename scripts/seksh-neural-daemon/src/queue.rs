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

    // The most recently used commands, newest first
    pub fn recent(&self, limit: usize) -> Vec<Arc<str>> {
        if limit == 0 {
            return Vec::new();
        }

        let mut recent = Vec::new();
        let mut index = self.list.back();

        while let Some(id) = index {
            recent.push(Arc::clone(&self.nodes[id]));
            if recent.len() == limit {
                break;
            }
            index = self.list.prev_of(&self.nodes, id);
        }

        recent
    }

    // Return prefix matches ordered newest-first
    pub fn prefix_matches<'a>(&'a self, prefix: &str, limit: usize) -> Vec<&'a str> {
        if limit == 0 {
            return Vec::new();
        }

        let mut matches: Vec<&str> = Vec::new();
        let mut index = self.list.back();

        while let Some(id) = index {
            if self.nodes[id].starts_with(prefix) {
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
        queue.touch("alpha".into());
        queue.touch("beta".into());
        queue.touch("gamma".into());

        assert_eq!(queue.prefix_matches("", 10), vec!["gamma", "beta", "alpha"]);
    }
}