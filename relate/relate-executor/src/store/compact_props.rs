//! The compact live property map (ADR-0033) and the tagged-JSON byte
//! counters it shares with the relationship payload, in their own module:
//! the store's property-record half, split out of `store.rs` so the parent
//! keeps the live records (the repo's one-theme-per-file shape).

use std::collections::BTreeMap;
use std::io::Write;

use relate_core::{Error, PropertyMap, Result, Value};

use super::{Interner, NameCache};
use crate::props::is_stored_property;

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct CompactProps {
    keys: Vec<u32>,
    vals: Vec<Value>,
}

impl CompactProps {
    pub(crate) fn from_map(interner: &Interner, map: BTreeMap<String, Value>) -> Self {
        Self::from_entries(
            map.into_iter()
                .map(|(key, value)| (interner.intern(&key), value)),
        )
    }

    /// [`Self::from_map`] over a shared map read in place — the restore
    /// row's shape: keys are interned through the slice's [`NameCache`] and
    /// values cloned (each a shared payload or a scalar), so the map is never
    /// deep-cloned and each distinct key is looked up once per slice.
    pub(crate) fn from_map_ref(
        interner: &Interner,
        names: &mut NameCache,
        map: &PropertyMap,
    ) -> Self {
        Self::from_entries(
            map.iter()
                .map(|(key, value)| (names.id(interner, key), value.clone())),
        )
    }

    /// [`Self::from_map_ref`] sized to the stored count exactly — the
    /// checkpoint node restore's shape. A restore knows each node's final
    /// property count, so the reserved ladder's slack (up to the next power
    /// of two) is dead capacity until a later write: both vectors are
    /// allocated once at the counted size, with no ladder transient. The
    /// first `set` or `remove` re-fits to the ladder ([`Self::fit`]), so
    /// live growth keeps its policy. Scope is node property vectors: the
    /// relationship restore keeps [`Self::from_map_ref`]. The byte account
    /// still charges the ladder
    /// ([`crate::memory::live_node_account_live`] reads the length), so a
    /// restored record is over-charged by its slack; [`Self::heap_bytes`]
    /// is the physical figure.
    pub(crate) fn from_map_ref_exact(
        interner: &Interner,
        names: &mut NameCache,
        map: &PropertyMap,
    ) -> Self {
        let stored = map.iter().filter(|(_, v)| is_stored_property(v)).count();
        let mut keys = Vec::with_capacity(stored);
        let mut vals = Vec::with_capacity(stored);
        for (key, value) in map.iter().filter(|(_, v)| is_stored_property(v)) {
            keys.push(names.id(interner, key));
            vals.push(value.clone());
        }
        Self { keys, vals }
    }

    /// The one fill the ladder-sized spellings feed: interned key ids beside
    /// their stored values (see [`is_stored_property`]), fitted.
    fn from_entries(entries: impl Iterator<Item = (u32, Value)>) -> Self {
        let (keys, vals) = entries
            .filter(|(_, value)| is_stored_property(value))
            .unzip();
        let mut props = Self { keys, vals };
        props.fit();
        props
    }

    /// Physical heap of the two vectors, from their real capacities — not
    /// the length-only model the byte account charges.
    #[cfg(any(test, feature = "research"))]
    pub(crate) fn heap_bytes(&self) -> u64 {
        use crate::memory::vec_heap_exact;
        use std::mem::size_of;
        vec_heap_exact(self.keys.capacity(), size_of::<u32>() as u64)
            + vec_heap_exact(self.vals.capacity(), size_of::<Value>() as u64)
    }

    pub(crate) fn to_map(&self, interner: &Interner) -> BTreeMap<String, Value> {
        let mut m = BTreeMap::new();
        for (k, v) in self.keys.iter().zip(self.vals.iter()) {
            m.insert(String::from(&*interner.get(*k)), v.clone());
        }
        m
    }

    /// The slot holding `key`, the one scan `get`/`set`/`remove` share.
    fn slot_of(&self, key: u32) -> Option<usize> {
        self.keys.iter().position(|&k| k == key)
    }

    pub(crate) fn get(&self, key: u32) -> Option<&Value> {
        self.slot_of(key).map(|i| &self.vals[i])
    }

    pub(crate) fn len(&self) -> usize {
        self.keys.len()
    }

    #[cfg(test)]
    pub(crate) fn key_capacity(&self) -> usize {
        self.keys.capacity()
    }

    #[cfg(test)]
    pub(crate) fn val_capacity(&self) -> usize {
        self.vals.capacity()
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = (u32, &Value)> {
        self.keys.iter().copied().zip(self.vals.iter())
    }

    fn fit(&mut self) {
        crate::memory::fit_reserved(&mut self.keys);
        crate::memory::fit_reserved(&mut self.vals);
    }

    pub(crate) fn keys_as_strings(&self, interner: &Interner) -> Vec<String> {
        self.keys
            .iter()
            .map(|k| String::from(&*interner.get(*k)))
            .collect()
    }

    pub(crate) fn set(&mut self, key: u32, value: Value) {
        if let Some(i) = self.slot_of(key) {
            self.vals[i] = value;
        } else {
            self.keys.push(key);
            self.vals.push(value);
            self.fit();
        }
    }

    pub(crate) fn remove(&mut self, key: u32) {
        if let Some(i) = self.slot_of(key) {
            self.keys.remove(i);
            self.vals.remove(i);
            self.fit();
        }
    }

    /// Tagged JSON byte length of this map, borrowing each value.
    pub(crate) fn tagged_json_len(&self, interner: &Interner) -> Result<u64> {
        json_len(&BorrowedProps {
            interner,
            props: self,
        })
    }
}

/// The one overflow message the byte-count arithmetic reports.
const BYTE_OVERFLOW_MSG: &str = "checkpoint byte count overflow";

struct ByteCount(u64);

impl Write for ByteCount {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 = self
            .0
            .checked_add(buf.len() as u64)
            .ok_or_else(|| std::io::Error::other(BYTE_OVERFLOW_MSG))?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub(super) fn json_len(value: &impl serde::Serialize) -> Result<u64> {
    let mut sink = ByteCount(0);
    serde_json::to_writer(&mut sink, value).map_err(|e| Error::storage(e.to_string()))?;
    Ok(sink.0)
}

pub(super) fn add_bytes(sum: u64, extra: u64) -> Result<u64> {
    sum.checked_add(extra)
        .ok_or_else(|| Error::storage(BYTE_OVERFLOW_MSG))
}

/// Property map serialized in stored order. JSON object length does not
/// depend on key order; values serialize through [`Value`]'s tagged form.
struct BorrowedProps<'a> {
    interner: &'a Interner,
    props: &'a CompactProps,
}

impl serde::Serialize for BorrowedProps<'_> {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(Some(self.props.keys.len()))?;
        for (key, value) in self.props.iter() {
            map.serialize_entry(self.interner.get(key).as_ref(), value)?;
        }
        map.end()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::{reserved_len, vec_heap_exact};

    use crate::test_support::{ladder_probe_props, LADDER_PROBE_COUNTS as COUNTS};

    fn row(n: usize) -> std::sync::Arc<PropertyMap> {
        PropertyMap::share(ladder_probe_props(n))
    }

    fn restored(interner: &Interner, n: usize) -> CompactProps {
        CompactProps::from_map_ref_exact(interner, &mut NameCache::default(), &row(n))
    }

    fn assert_ladder(p: &CompactProps) {
        assert_eq!(p.key_capacity(), reserved_len(p.len()));
        assert_eq!(p.val_capacity(), reserved_len(p.len()));
    }

    #[test]
    fn a_restored_vector_is_sized_to_its_count_and_heap_bytes_reads_capacity() {
        let interner = Interner::default();
        for n in COUNTS {
            let p = restored(&interner, n);
            assert_eq!((p.len(), p.key_capacity(), p.val_capacity()), (n, n, n));
            assert_eq!(
                p.heap_bytes(),
                vec_heap_exact(n, 4) + vec_heap_exact(n, std::mem::size_of::<Value>() as u64),
                "n = {n}"
            );
        }
    }

    #[test]
    fn the_reserved_spelling_keeps_the_ladder() {
        let interner = Interner::default();
        for n in COUNTS {
            let p = CompactProps::from_map_ref(&interner, &mut NameCache::default(), &row(n));
            assert_ladder(&p);
        }
    }

    #[test]
    fn the_first_add_to_a_restored_node_lands_on_the_ladder_and_keeps_everything() {
        let interner = Interner::default();
        for n in COUNTS {
            let mut p = restored(&interner, n);
            let before = p.to_map(&interner);
            p.set(interner.intern("extra"), Value::Int(-1));
            assert_eq!(p.len(), n + 1);
            assert_ladder(&p);
            let mut want = before;
            want.insert("extra".into(), Value::Int(-1));
            assert_eq!(p.to_map(&interner), want, "n = {n}");
        }
    }

    #[test]
    fn a_run_of_adds_on_a_restored_node_follows_the_ladder_not_one_realloc_each() {
        let interner = Interner::default();
        let start = 9;
        let adds = 200;
        let mut p = restored(&interner, start);
        let mut capacity_changes = 0;
        let mut last = p.val_capacity();
        for i in 0..adds {
            p.set(interner.intern(&format!("add{i}")), Value::Int(i));
            if p.val_capacity() != last {
                capacity_changes += 1;
                last = p.val_capacity();
            }
            assert_ladder(&p);
        }
        // The exact start rung (9) moves to 16 on the first add, then one
        // change per power of two up to the final length.
        let rungs = (start + 1..=start + adds as usize)
            .map(reserved_len)
            .collect::<std::collections::BTreeSet<_>>()
            .len();
        assert_eq!(capacity_changes, rungs);
        assert!(capacity_changes < adds as usize / 10);
        assert_eq!(p.len(), start + adds as usize);
    }

    #[test]
    fn a_live_written_vector_stays_on_the_ladder_through_sets_and_removes() {
        let interner = Interner::default();
        let mut p = CompactProps::default();
        for i in 0..40u32 {
            p.set(interner.intern(&format!("k{i}")), Value::Int(i as i64));
            assert_ladder(&p);
        }
        for i in (0..40u32).step_by(3) {
            p.remove(interner.intern(&format!("k{i}")));
            assert_ladder(&p);
        }
    }
}
