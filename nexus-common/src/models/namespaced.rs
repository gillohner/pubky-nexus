//! Namespaced posts: posts an app writes under its own namespace
//! (`/pub/{namespace}/v1/posts/{postId}/{editId}.json`), with the app's own kinds. Experimental.
//!
//! The watcher indexes them only for the namespaces its operator lists
//! (`[watcher] extra_post_namespaces`). Each one is a `NamespacedPost` node, never a `Post`, with
//! its own edge types, so no read that predates them can see one:
//!
//! - `(:User)-[:AUTHORED_NAMESPACED]->(:NamespacedPost)`
//! - `(:NamespacedPost)-[:NAMESPACED_REPLY]->(:Post | :Resource)` for its `parent`
//! - `(:NamespacedPost)-[:NAMESPACED_EMBED]->(:Post | :Resource)` for its `embed`
//!
//! The node holds the post's `namespace`, `kind`, `parent` and `embed` addresses as written,
//! the head version's `edit_id`, and per version the same fields without content
//! ([`NamespacedVersion`]). It never holds the post's `content`, nor anything derived from it:
//! clients read the content from the homeserver at [`NamespacedPostView::version_uri`].
//! Nothing about a namespaced post is cached in Redis.

use crate::db::graph::Query;
use crate::db::{exec_single_row, execute_graph_operation, fetch_all_rows_from_graph};
use crate::db::{fetch_key_from_graph, OperationOutcome};
use crate::models::error::ModelResult;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use utoipa::ToSchema;

/// The node label of a namespaced post.
pub const NAMESPACED_POST_LABEL: &str = "NamespacedPost";
/// The edge from the author to a namespaced post.
pub const AUTHORED_NAMESPACED: &str = "AUTHORED_NAMESPACED";
/// The edge from a namespaced post to what its `parent` names.
pub const NAMESPACED_REPLY: &str = "NAMESPACED_REPLY";
/// The edge from a namespaced post to what its `embed` names.
pub const NAMESPACED_EMBED: &str = "NAMESPACED_EMBED";

/// A Cypher predicate on a Resource bound to `r`: true when every relationship it has is a
/// namespaced post's (and it has one). The Resource reads that predate namespaced posts treat
/// such a Resource as absent, so a Resource that only namespaced posts name reads as before.
pub const RESOURCE_ONLY_NAMESPACED: &str =
    "(EXISTS { (r)<-[:NAMESPACED_REPLY|NAMESPACED_EMBED]-() } \
     AND NOT EXISTS { (r)-[e]-() WHERE NOT type(e) IN ['NAMESPACED_REPLY', 'NAMESPACED_EMBED'] })";

/// One version of a namespaced post as the index keeps it: its kind and references, never its
/// content.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct NamespacedVersion {
    pub kind: String,
    pub parent: Option<String>,
    pub embed: Option<String>,
    /// The readable `-{label}` of the version's file name, so its address can be rebuilt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

/// The versions of one namespaced post, by edit id. Edit ids are timestamp ids, so the
/// bytewise greatest is the newest: the head.
pub type NamespacedVersions = BTreeMap<String, NamespacedVersion>;

/// What a `parent` or `embed` becomes in the graph. A Resource a namespaced post creates gets
/// no `indexed_at`: the first tag or social post that names it sets that, as if it created it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NamespacedTarget {
    /// A social post, by its author and id: an edge to its `Post` node, which must exist.
    Post { author_id: String, post_id: String },
    /// A web link or another app's object: an edge to the shared `Resource` node, created when
    /// missing, with the id and normalised URI tags use.
    Resource {
        id: String,
        uri: String,
        scheme: String,
    },
    /// Nothing Nexus references: no edge, the address is kept on the node only.
    None,
}

/// The head of a namespaced post, written over the node and its edges.
#[derive(Clone, Debug)]
pub struct NamespacedPostWrite {
    pub author_id: String,
    pub namespace: String,
    pub post_id: String,
    /// The versionless address, `pubky://{author}/pub/{namespace}/v1/posts/{postId}`: the
    /// node's key.
    pub uri: String,
    /// The head's edit id and the address of the head version's file.
    pub edit_id: String,
    pub version_uri: String,
    pub head: NamespacedVersion,
    pub parent_target: NamespacedTarget,
    pub embed_target: NamespacedTarget,
    /// Every live version, the head included.
    pub versions: NamespacedVersions,
    /// When the post is first indexed, in Unix ms; kept by later writes.
    pub at: i64,
}

/// A namespaced post as the reads return it: its address, namespace, kind, author and
/// references. Never its content: read that from the homeserver at `version_uri`.
#[derive(Serialize, Deserialize, ToSchema, Clone, Debug, PartialEq, Eq)]
pub struct NamespacedPostView {
    /// The post id (a timestamp id).
    pub id: String,
    pub author: String,
    pub namespace: String,
    pub kind: String,
    /// The post's versionless address, `pubky://{author}/pub/{namespace}/v1/posts/{id}`.
    pub uri: String,
    /// The head version's edit id.
    pub edit_id: String,
    /// The head version's file, where the content is read.
    pub version_uri: String,
    /// The `parent` address as written, if any.
    pub parent: Option<String>,
    /// The `embed` address as written, if any.
    pub embed: Option<String>,
    /// When Nexus first indexed the post, Unix ms.
    pub indexed_at: i64,
}

/// Counts of a namespace's posts replying to one Resource, per kind, with the newest of each.
#[derive(Serialize, Deserialize, ToSchema, Clone, Debug, Default, PartialEq, Eq)]
pub struct NamespacedCounts {
    pub namespace: String,
    /// Live posts per kind. Kinds with none are absent.
    pub counts: BTreeMap<String, i64>,
    /// The newest post per kind, by `indexed_at`.
    pub latest: BTreeMap<String, NamespacedPostView>,
}

/// The filters of the namespaced post stream. `namespace` is required.
#[derive(Clone, Debug, Default)]
pub struct NamespacedStreamFilter {
    pub namespace: String,
    pub kind: Option<String>,
    pub author: Option<String>,
    pub parent: Option<NamespacedTarget>,
    /// Upper bound on `indexed_at` (inclusive), as the post streams' `start`.
    pub start: Option<i64>,
    /// Lower bound on `indexed_at` (inclusive), as the post streams' `end`.
    pub end: Option<i64>,
    pub skip: usize,
    pub limit: usize,
}

/// The projection every read returns, for a node bound to `np` and its author to `u`.
const VIEW_PROJECTION: &str = "np { .id, .namespace, .kind, .uri, .edit_id, .version_uri, \
     .parent, .embed, .indexed_at, author: u.id }";

/// The stored versions of the post at `uri`, or `None` when the post is not indexed.
pub async fn get_versions(uri: &str) -> ModelResult<Option<NamespacedVersions>> {
    let query = Query::new(
        "namespaced_post_versions",
        "MATCH (np:NamespacedPost {uri: $uri}) RETURN np.versions AS versions",
    )
    .param("uri", uri);
    let Some(json) = fetch_key_from_graph::<String>(query, "versions").await? else {
        return Ok(None);
    };
    let versions = serde_json::from_str(&json).map_err(|e| {
        crate::models::error::ModelError::InvalidInput(format!(
            "unreadable namespaced post versions at {uri}: {e}"
        ))
    })?;
    Ok(Some(versions))
}

/// The Cypher clause that matches a `Post` target bound to `var`, or nothing.
fn match_post(var: &str, target: &NamespacedTarget) -> String {
    match target {
        NamespacedTarget::Post { .. } => format!(
            "MATCH ({var}:Post {{id: ${var}_post_id}}) \
             WHERE EXISTS {{ (:User {{id: ${var}_author_id}})-[:AUTHORED]->({var}) }}\n"
        ),
        _ => String::new(),
    }
}

/// The Cypher clause that writes the `edge` from `np` to the target bound to `var`.
fn write_edge(var: &str, edge: &str, target: &NamespacedTarget) -> String {
    match target {
        NamespacedTarget::Post { .. } => format!("MERGE (np)-[:{edge}]->({var})\n"),
        NamespacedTarget::Resource { .. } => format!(
            "MERGE ({var}_r:Resource {{id: ${var}_rid}}) \
             ON CREATE SET {var}_r.uri = ${var}_ruri, {var}_r.scheme = ${var}_rscheme\n\
             MERGE (np)-[:{edge}]->({var}_r)\n"
        ),
        NamespacedTarget::None => String::new(),
    }
}

fn target_params(query: Query, var: &str, target: &NamespacedTarget) -> Query {
    match target {
        NamespacedTarget::Post { author_id, post_id } => query
            .param(&format!("{var}_author_id"), author_id.as_str())
            .param(&format!("{var}_post_id"), post_id.as_str()),
        NamespacedTarget::Resource { id, uri, scheme } => query
            .param(&format!("{var}_rid"), id.as_str())
            .param(&format!("{var}_ruri"), uri.as_str())
            .param(&format!("{var}_rscheme"), scheme.as_str()),
        NamespacedTarget::None => query,
    }
}

/// The query behind [`put`].
pub fn put_query(write: &NamespacedPostWrite) -> ModelResult<Query> {
    let versions = serde_json::to_string(&write.versions)
        .map_err(|e| crate::models::error::ModelError::InvalidInput(e.to_string()))?;
    // Every target the write needs must exist first: the author and any parent or embed post.
    // A missing one returns no row, which the caller reads as a missing dependency.
    let mut cypher = String::from("MATCH (u:User {id: $author_id})\n");
    cypher.push_str(&match_post("parent", &write.parent_target));
    cypher.push_str(&match_post("embed", &write.embed_target));
    let carried = {
        let mut vars = vec!["u"];
        if matches!(write.parent_target, NamespacedTarget::Post { .. }) {
            vars.push("parent");
        }
        if matches!(write.embed_target, NamespacedTarget::Post { .. }) {
            vars.push("embed");
        }
        vars.join(", ")
    };
    cypher.push_str(&format!(
        "OPTIONAL MATCH (existing:NamespacedPost {{uri: $uri}})
         WITH {carried}, existing IS NOT NULL AS flag
         MERGE (np:NamespacedPost {{uri: $uri}})
         ON CREATE SET np.indexed_at = $at
         SET np.id = $post_id, np.author_id = $author_id, np.namespace = $namespace,
             np.kind = $kind, np.parent = $parent, np.embed = $embed,
             np.edit_id = $edit_id, np.version_uri = $version_uri, np.versions = $versions,
             np.updated_at = $at
         MERGE (u)-[:AUTHORED_NAMESPACED]->(np)
         WITH {carried}, np, flag,
              [(np)-[:NAMESPACED_REPLY|NAMESPACED_EMBED]->(old:Resource) | old] AS old_resources
         CALL (np) {{ MATCH (np)-[e:NAMESPACED_REPLY|NAMESPACED_EMBED]->() DELETE e }}
         "
    ));
    cypher.push_str(&write_edge(
        "parent",
        NAMESPACED_REPLY,
        &write.parent_target,
    ));
    cypher.push_str(&write_edge("embed", NAMESPACED_EMBED, &write.embed_target));
    // A Resource this post named before and nothing names now is deleted, as a post's.
    cypher.push_str(
        "WITH DISTINCT np, flag, old_resources
         CALL (old_resources) {
             UNWIND old_resources AS r
             WITH DISTINCT r WHERE NOT EXISTS { (r)--() }
             DELETE r
         }
         RETURN flag",
    );
    let query = Query::new("namespaced_post_put", cypher)
        .param("author_id", write.author_id.as_str())
        .param("namespace", write.namespace.as_str())
        .param("post_id", write.post_id.as_str())
        .param("uri", write.uri.as_str())
        .param("kind", write.head.kind.as_str())
        .param("parent", write.head.parent.clone())
        .param("embed", write.head.embed.clone())
        .param("edit_id", write.edit_id.as_str())
        .param("version_uri", write.version_uri.as_str())
        .param("versions", versions)
        .param("at", write.at);
    let query = target_params(query, "parent", &write.parent_target);
    Ok(target_params(query, "embed", &write.embed_target))
}

/// Writes the head over the post's node and edges, creating them when missing.
/// [`OperationOutcome::MissingDependency`] when the author or a post it names is not indexed.
pub async fn put(write: &NamespacedPostWrite) -> ModelResult<OperationOutcome> {
    Ok(execute_graph_operation(put_query(write)?).await?)
}

/// The query behind [`delete`].
pub fn delete_query(uri: &str) -> Query {
    Query::new(
        "namespaced_post_delete",
        "MATCH (np:NamespacedPost {uri: $uri})
         WITH np, [(np)-[:NAMESPACED_REPLY|NAMESPACED_EMBED]->(r:Resource) | r] AS old_resources
         DETACH DELETE np
         WITH old_resources
         CALL (old_resources) {
             UNWIND old_resources AS r
             WITH DISTINCT r WHERE NOT EXISTS { (r)--() }
             DELETE r
         }
         RETURN true AS flag",
    )
    .param("uri", uri)
}

/// Deletes the post at `uri` with its edges, and every Resource it named that nothing else
/// names. Deleting a post that is not indexed does nothing.
pub async fn delete(uri: &str) -> ModelResult<()> {
    Ok(exec_single_row(delete_query(uri)).await?)
}

/// Deletes every namespaced post of `author_id` with its edges, and each Resource only they
/// named: a user deleted for good takes their namespaced posts along.
pub async fn delete_by_author(author_id: &str) -> ModelResult<()> {
    let query = Query::new(
        "namespaced_posts_delete_by_author",
        "MATCH (:User {id: $author_id})-[:AUTHORED_NAMESPACED]->(np:NamespacedPost)
         WITH collect(np) AS posts
         WITH posts,
              [np IN posts | [(np)-[:NAMESPACED_REPLY|NAMESPACED_EMBED]->(r:Resource) | r]] AS nested
         CALL (posts) { UNWIND posts AS np DETACH DELETE np }
         WITH reduce(acc = [], rs IN nested | acc + rs) AS old_resources
         CALL (old_resources) {
             UNWIND old_resources AS r
             WITH DISTINCT r WHERE NOT EXISTS { (r)--() }
             DELETE r
         }
         RETURN true AS flag",
    )
    .param("author_id", author_id);
    Ok(exec_single_row(query).await?)
}

/// The Cypher condition on a parent filter, for a node bound to `np`.
fn parent_condition(parent: &NamespacedTarget) -> &'static str {
    match parent {
        NamespacedTarget::Post { .. } => {
            "EXISTS { (np)-[:NAMESPACED_REPLY]->(pp:Post {id: $parent_post_id})<-[:AUTHORED]-(:User {id: $parent_author_id}) }"
        }
        NamespacedTarget::Resource { .. } => {
            "EXISTS { (np)-[:NAMESPACED_REPLY]->(:Resource {id: $parent_rid}) }"
        }
        NamespacedTarget::None => "false",
    }
}

/// The query behind [`stream`].
pub fn stream_query(filter: &NamespacedStreamFilter) -> Query {
    let mut conditions = vec![
        "($kind IS NULL OR np.kind = $kind)",
        "($author IS NULL OR u.id = $author)",
        "($start IS NULL OR np.indexed_at <= $start)",
        "($end IS NULL OR np.indexed_at >= $end)",
    ];
    if let Some(parent) = &filter.parent {
        conditions.push(parent_condition(parent));
    }
    let cypher = format!(
        "MATCH (u:User)-[:AUTHORED_NAMESPACED]->(np:NamespacedPost {{namespace: $namespace}})
         WHERE {}
         RETURN {VIEW_PROJECTION} AS post
         ORDER BY np.indexed_at DESC, u.id, np.id
         SKIP $skip LIMIT $limit",
        conditions.join("\n           AND ")
    );
    let query = Query::new("namespaced_post_stream", cypher)
        .param("namespace", filter.namespace.as_str())
        .param("kind", filter.kind.clone())
        .param("author", filter.author.clone())
        .param("start", filter.start)
        .param("end", filter.end)
        .param("skip", filter.skip as i64)
        .param("limit", filter.limit as i64);
    match &filter.parent {
        Some(parent) => target_params(query, "parent", parent),
        None => query,
    }
}

/// A page of a namespace's posts, newest first by `indexed_at`, with author and id ties.
pub async fn stream(filter: &NamespacedStreamFilter) -> ModelResult<Vec<NamespacedPostView>> {
    let rows = fetch_all_rows_from_graph(stream_query(filter)).await?;
    let mut posts = Vec::with_capacity(rows.len());
    for row in rows {
        posts.push(row.get::<NamespacedPostView>("post")?);
    }
    Ok(posts)
}

/// The query behind [`counts_for_resource`].
pub fn counts_query(resource_id: &str, namespace: &str) -> Query {
    Query::new(
        "namespaced_post_counts",
        format!(
            "MATCH (r:Resource {{id: $resource_id}})<-[:NAMESPACED_REPLY]-(np:NamespacedPost {{namespace: $namespace}})<-[:AUTHORED_NAMESPACED]-(u:User)
             WITH np, u ORDER BY np.indexed_at DESC, u.id, np.id
             WITH np.kind AS kind, collect({VIEW_PROJECTION}) AS posts
             RETURN kind, size(posts) AS count, posts[0] AS latest
             ORDER BY kind"
        ),
    )
    .param("resource_id", resource_id)
    .param("namespace", namespace)
}

/// Per kind, how many posts of `namespace` reply to the Resource `resource_id`, and the newest.
pub async fn counts_for_resource(
    resource_id: &str,
    namespace: &str,
) -> ModelResult<NamespacedCounts> {
    let rows = fetch_all_rows_from_graph(counts_query(resource_id, namespace)).await?;
    let mut counts = NamespacedCounts {
        namespace: namespace.to_string(),
        ..Default::default()
    };
    for row in rows {
        let kind: String = row.get("kind")?;
        counts.counts.insert(kind.clone(), row.get("count")?);
        counts.latest.insert(kind, row.get("latest")?);
    }
    Ok(counts)
}

/// Every property a `NamespacedPost` node holds, for tests that prove what is stored.
pub async fn stored_properties(uri: &str) -> ModelResult<Option<HashMap<String, String>>> {
    let query = Query::new(
        "namespaced_post_properties",
        "MATCH (np:NamespacedPost {uri: $uri})
         RETURN [k IN keys(np) | [k, toString(np[k])]] AS props",
    )
    .param("uri", uri);
    let Some(pairs) = fetch_key_from_graph::<Vec<Vec<String>>>(query, "props").await? else {
        return Ok(None);
    };
    Ok(Some(
        pairs
            .into_iter()
            .filter_map(|pair| match pair.as_slice() {
                [k, v] => Some((k.clone(), v.clone())),
                _ => None,
            })
            .collect(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(parent: NamespacedTarget, embed: NamespacedTarget) -> NamespacedPostWrite {
        NamespacedPostWrite {
            author_id: "a".into(),
            namespace: "maps".into(),
            post_id: "0034GTJ9NFM00".into(),
            uri: "pubky://a/pub/maps/v1/posts/0034GTJ9NFM00".into(),
            edit_id: "0034GTJ9NFM00".into(),
            version_uri: "pubky://a/pub/maps/v1/posts/0034GTJ9NFM00/0034GTJ9NFM00.json".into(),
            head: NamespacedVersion {
                kind: "paid".into(),
                parent: None,
                embed: None,
                label: None,
            },
            parent_target: parent,
            embed_target: embed,
            versions: NamespacedVersions::new(),
            at: 1,
        }
    }

    /// No query writes or reads a `content` property, nor a label or edge type upstream reads.
    #[test]
    fn no_query_names_content_or_an_upstream_post_edge() {
        let resource = NamespacedTarget::Resource {
            id: "rid".into(),
            uri: "https://www.openstreetmap.org/node/1".into(),
            scheme: "https".into(),
        };
        let post = NamespacedTarget::Post {
            author_id: "b".into(),
            post_id: "0034GTJ9NFM01".into(),
        };
        let queries = [
            put_query(&write(resource.clone(), post.clone())).unwrap(),
            put_query(&write(post.clone(), NamespacedTarget::None)).unwrap(),
            delete_query("u"),
            stream_query(&NamespacedStreamFilter {
                namespace: "maps".into(),
                parent: Some(resource),
                ..Default::default()
            }),
            stream_query(&NamespacedStreamFilter {
                namespace: "maps".into(),
                parent: Some(post),
                ..Default::default()
            }),
            counts_query("rid", "maps"),
        ];
        for query in queries {
            let cypher = query.to_cypher_populated();
            assert!(!cypher.contains("content"), "{cypher}");
            for upstream in [
                "(np:Post",
                ":AUTHORED]->(np",
                "[:REPLIED]",
                "[:EMBEDS]",
                ":COLLECTED",
            ] {
                assert!(!cypher.contains(upstream), "{upstream} in {cypher}");
            }
        }
    }
}
