// Copyright 2021-Present Datadog, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! The [`FeuerCache`] of builds without the `feuer` feature: every cache is disabled.

use std::hash::Hash;

use crate::OwnedBytes;

/// A cache for immutable encoded results. Without the `feuer` feature, caching is disabled:
/// every lookup misses and every insertion is dropped.
pub struct FeuerCache {
    _private: (),
}

impl FeuerCache {
    /// Opens a disabled cache, whatever the capacity.
    pub fn memory(
        _capacity: u64,
        _cache_name: &'static str,
        _estimated_average_object_size: u64,
    ) -> anyhow::Result<Self> {
        Ok(Self { _private: () })
    }

    /// Returns `None`: the cache holds nothing.
    pub async fn get(&self, _key: &(impl Hash + ?Sized)) -> Option<OwnedBytes> {
        None
    }

    /// Drops `bytes`: the cache holds nothing.
    pub fn put(&self, _key: &(impl Hash + ?Sized), _bytes: OwnedBytes) {}
}
