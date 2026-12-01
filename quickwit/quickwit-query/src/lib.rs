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

//! QueryDSL partially compatible with Elasticsearch/Opensearch QueryDSL.
//! See documentation here:
//! <https://www.elastic.co/guide/en/elasticsearch/reference/current/query-dsl.html>

// As you add queries in this file please insert it in the order of the OpenSearch 2.6
// documentation (the opensearch documentation has a nicer structure than that of ES).
// https://opensearch.org/docs/2.6/query-dsl/term/
//
// For the individual detailed API documentation however, you should refer to elastic
// documentation.

/// Expands the items it is given only when this crate is built with `jitexpr`, that is,
/// when [`query_ast::QueryAst::CalcField`] exists.
///
/// Hidden contract: a dependent crate's calc-field code (visitor overrides, imports) must
/// follow the presence of the variant, not that crate's own feature. Cargo unifies
/// `quickwit-query/jitexpr` across the build, so a dependent that gated its code on its own
/// feature would lose its `visit_calc_field` overrides, silently, whenever another crate turned
/// the variant on. Wrapping that code in this macro ties it to the variant.
#[cfg(feature = "jitexpr")]
#[doc(hidden)]
#[macro_export]
macro_rules! if_jitexpr {
    ($($item:item)*) => {
        $($item)*
    };
}

/// See the `jitexpr` variant of this macro.
#[cfg(not(feature = "jitexpr"))]
#[doc(hidden)]
#[macro_export]
macro_rules! if_jitexpr {
    ($($item:item)*) => {};
}

pub mod aggregations;
mod elastic_query_dsl;
mod error;
mod json_literal;
mod not_nan_f32;
pub mod query_ast;
pub mod tokenizers;

pub use elastic_query_dsl::{ElasticQueryDsl, OneFieldMap};
pub use error::InvalidQuery;
pub use json_literal::{InterpretUserInput, JsonLiteral};
pub(crate) use not_nan_f32::NotNaNf32;
pub use query_ast::utils::find_field_or_hit_dynamic;
use serde::{Deserialize, Serialize};
pub use tantivy::query::Query as TantivyQuery;
pub use tokenizers::{
    CodeTokenizer, DEFAULT_REMOVE_TOKEN_LENGTH, create_default_quickwit_tokenizer_manager,
    get_quickwit_fastfield_normalizer_manager,
};

#[derive(Serialize, Deserialize, Debug, Default, Copy, Clone, Eq, PartialEq)]
pub enum BooleanOperand {
    #[serde(alias = "AND")]
    And,
    #[default]
    #[serde(alias = "OR")]
    Or,
}

#[derive(Serialize, Deserialize, Debug, Copy, Clone, Eq, PartialEq, Default)]
pub enum MatchAllOrNone {
    #[serde(rename = "none")]
    #[default]
    MatchNone,
    #[serde(rename = "all")]
    MatchAll,
}

impl MatchAllOrNone {
    pub fn is_none(&self) -> bool {
        self == &MatchAllOrNone::MatchNone
    }
}
