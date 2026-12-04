//! TagLib's `PropertyMap`: keys kept in upper case (ASCII letters), values in insertion order,
//! keys in TagLib's string order.

use std::collections::BTreeMap;

use super::tstring::TStr;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct PropertyMap {
    map: BTreeMap<TStr, Vec<TStr>>,
}

impl PropertyMap {
    pub(crate) fn new() -> PropertyMap {
        PropertyMap::default()
    }

    /// `insert`: appends to the values a key already has.
    pub(crate) fn insert(&mut self, key: &TStr, values: Vec<TStr>) {
        self.map.entry(key.upper()).or_default().extend(values);
    }

    /// `replace`.
    pub(crate) fn replace(&mut self, key: &TStr, values: Vec<TStr>) {
        self.map.insert(key.upper(), values);
    }

    /// `operator[]`: the key's values, made empty when it has none.
    pub(crate) fn entry(&mut self, key: &TStr) -> &mut Vec<TStr> {
        self.map.entry(key.upper()).or_default()
    }

    /// `map["KEY"].append(value)`.
    pub(crate) fn append(&mut self, key: &str, value: TStr) {
        self.entry(&TStr::lit(key)).push(value);
    }

    pub(crate) fn contains(&self, key: &TStr) -> bool {
        self.map.contains_key(&key.upper())
    }

    pub(crate) fn get(&self, key: &TStr) -> Option<&Vec<TStr>> {
        self.map.get(&key.upper())
    }

    /// `merge`: every key of `other` inserted.
    pub(crate) fn merge(&mut self, other: &PropertyMap) {
        for (key, values) in &other.map {
            self.insert(key, values.clone());
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = (&TStr, &Vec<TStr>)> {
        self.map.iter()
    }

    /// go-taglib's rows for this map: `KEY\tvalue`, one per value, in map order.
    pub(crate) fn rows(&self) -> Vec<TStr> {
        let tab = TStr::lit("\t");
        let mut rows = Vec::new();
        for (key, values) in &self.map {
            for value in values {
                rows.push(key.plus(&tab).plus(value));
            }
        }
        rows
    }
}
