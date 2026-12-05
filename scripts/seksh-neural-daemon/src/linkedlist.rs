// Fork from https://github.com/quininer/linkedhashmap/blob/master/src/linkedlist.rs

use std::cmp;
use std::fmt;
use std::hash::{ Hash, Hasher };
use std::marker::PhantomData;
use std::ops::{ Index, IndexMut };

#[derive(Debug)]
pub struct LinkedList<T> {
    start: Option<Id<T>>,
    end: Option<Id<T>>,
}

pub struct Node<T> {
    value: T,
    prev: Option<Id<T>>,
    next: Option<Id<T>>,
}

pub struct Id<T>(slotmap::KeyData, PhantomData<fn(T)>);

pub struct NodePool<T>(slotmap::SlotMap<Id<T>, Node<T>>);

impl<T> Default for LinkedList<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> LinkedList<T> {
    pub const fn new() -> LinkedList<T> {
        LinkedList {
            start: None,
            end: None,
        }
    }

    pub fn push(&mut self, NodePool(slab): &mut NodePool<T>, value: T) -> Id<T> {
        let index = slab.insert(Node {
            value,
            prev: self.end.or(self.start),
            next: None,
        });

        if let Some(old_end) = self.end.replace(index) {
            slab[old_end].next = Some(index);
        } else {
            self.start = Some(index);
        }

        index
    }

    pub fn back(&self) -> Option<Id<T>> {
        self.end
    }

    pub fn prev_of(&self, NodePool(slab): &NodePool<T>, index: Id<T>) -> Option<Id<T>> {
        slab.get(index)?.prev
    }

    pub fn pop_front(&mut self, NodePool(slab): &mut NodePool<T>) -> Option<T> {
        let index = self.start?;
        let node = slab.remove(index)?;

        debug_assert!(node.prev.is_none());

        self.start = node.next;

        if let Some(index) = self.start {
            slab[index].prev.take();
        }

        if Some(index) == self.end {
            self.end.take();
        }

        Some(node.value)
    }

    pub fn touch<'a>(
        &mut self,
        NodePool(slab): &'a mut NodePool<T>,
        index: Id<T>,
    ) -> Option<&'a mut T> {
        let (node_prev, node_next) = {
            let node = slab.get(index)?;
            (node.prev, node.next)
        };

        if let Some(next) = node_next {
            slab[next].prev = node_prev;
        } else {
            debug_assert_eq!(Some(index), self.end);

            return Some(&mut slab[index].value);
        }

        if let Some(prev) = node_prev {
            slab[prev].next = node_next;
        } else {
            self.start = node_next;
        }

        let end = self.end.replace(index)?;
        slab[end].next = Some(index);

        let node = &mut slab[index];
        node.prev = Some(end);
        node.next.take();

        Some(&mut node.value)
    }
}

impl<T> Default for NodePool<T> {
    fn default() -> Self {
        NodePool(slotmap::SlotMap::with_key())
    }
}

impl<T> NodePool<T> {
    #[inline]
    pub fn len(&self) -> usize {
        self.0.len()
    }
}

impl<T> Index<Id<T>> for NodePool<T> {
    type Output = T;

    fn index(&self, index: Id<T>) -> &T {
        &self.0[index].value
    }
}

impl<T> IndexMut<Id<T>> for NodePool<T> {
    fn index_mut(&mut self, index: Id<T>) -> &mut T {
        &mut self.0[index].value
    }
}

unsafe impl<T> slotmap::Key for Id<T> {
    fn data(&self) -> slotmap::KeyData {
        self.0
    }
}

impl<T> From<slotmap::KeyData> for Id<T> {
    fn from(data: slotmap::KeyData) -> Self {
        Id(data, PhantomData)
    }
}

impl<T> Clone for Id<T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Copy for Id<T> {}

impl<T> Default for Id<T> {
    fn default() -> Self {
        Id(slotmap::KeyData::default(), PhantomData)
    }
}

impl<T> PartialEq for Id<T> {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl<T> Eq for Id<T> {}

impl<T> PartialOrd for Id<T> {
    fn partial_cmp(&self, other: &Self) -> Option<cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl<T> Ord for Id<T> {
    fn cmp(&self, other: &Self) -> cmp::Ordering {
        self.0.cmp(&other.0)
    }
}

impl<T> Hash for Id<T> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.hash(state)
    }
}

impl<T> fmt::Debug for Id<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Id").field(&self.0).finish()
    }
}
