//! Namespaced posts (experimental), served under `/v1` only (`V1::own_routes`):
//!
//! - `GET /v1/stream/posts/namespaced`: a namespace's posts, newest first, filtered by kind,
//!   author and parent;
//! - `GET /v1/resource/{resource_id}/namespaced/counts` and
//!   `GET /v1/resource/by-uri/namespaced/counts`: per kind, how many posts of a namespace reply
//!   to a Resource, with the newest of each.
//!
//! None returns content: clients read it from the homeserver at each post's `version_uri`.
//! Every read comes from the graph; nothing is cached.

use crate::models::{BoundedLimit, BoundedPagination, BoundedSkip, PubkyId, ResourceId};
use crate::routes::v0::endpoints::{
    RESOURCE_BY_URI_NAMESPACED_COUNTS_ROUTE, RESOURCE_NAMESPACED_COUNTS_ROUTE,
    STREAM_NAMESPACED_POSTS_ROUTE,
};
use crate::routes::v0::resource::MAX_URI_LENGTH;
use crate::routes::{Path, Query};
use crate::{Error, Result};
use axum::Json;
use nexus_common::config::watcher::check_extra_post_namespace;
use nexus_common::models::namespaced::{
    self, NamespacedCounts, NamespacedPostView, NamespacedStreamFilter, NamespacedTarget,
};
use nexus_common::universal_tag::normalize::{normalize_uri, resource_id};
use pubky_social_specs::legacy_v0::{self, ExtendedParsedUri};
use pubky_social_specs::{is_valid_namespaced_kind, ParsedUri, Resource};
use serde::Deserialize;
use tracing::debug;

/// The stream's query. `namespace` is required.
#[derive(Deserialize, Debug)]
pub struct NamespacedStreamQuery {
    pub namespace: String,
    pub kind: Option<String>,
    pub parent: Option<String>,
    pub author: Option<PubkyId>,
    #[serde(flatten)]
    pub pagination: BoundedPagination<10_000, 20, 100>,
    pub start: Option<i64>,
    pub end: Option<i64>,
}

#[derive(Deserialize, Debug)]
pub struct NamespacedCountsQuery {
    pub namespace: String,
}

#[derive(Deserialize, Debug)]
pub struct NamespacedCountsByUriQuery {
    pub uri: String,
    pub namespace: String,
}

fn check_namespace(namespace: &str) -> Result<()> {
    check_extra_post_namespace(namespace)
        .map_err(|e| Error::invalid_input(e.replace("extra_post_namespaces: ", "namespace: ")))
}

fn check_uri_length(uri: &str) -> Result<()> {
    if uri.len() > MAX_URI_LENGTH {
        return Err(Error::invalid_input(format!(
            "URI too long (max {MAX_URI_LENGTH} bytes)"
        )));
    }
    Ok(())
}

/// What a `parent` address names, as the watcher resolves a post's `parent`: a social post
/// (`social/v1` or `pubky.app`) by its author and id, anything else by the Resource id tags use
/// for its normalised URI.
pub fn parent_target(uri: &str) -> Result<NamespacedTarget> {
    check_uri_length(uri)?;
    if let Ok(ParsedUri {
        user_id,
        resource: Resource::Post { id, .. },
        ..
    }) = ParsedUri::try_from(uri)
    {
        return Ok(NamespacedTarget::Post {
            author_id: user_id.to_string(),
            post_id: id,
        });
    }
    if let Ok(ExtendedParsedUri::PubkyApp {
        user_id,
        resource: legacy_v0::Resource::Post(id),
    }) = ExtendedParsedUri::try_from(uri)
    {
        return Ok(NamespacedTarget::Post {
            author_id: user_id.to_string(),
            post_id: id,
        });
    }
    let (normalized, scheme) = normalize_uri(uri).map_err(Error::invalid_input)?;
    Ok(NamespacedTarget::Resource {
        id: resource_id(&normalized),
        uri: normalized,
        scheme,
    })
}

#[utoipa::path(get, path = STREAM_NAMESPACED_POSTS_ROUTE, tag = "Namespaced posts (experimental)",
    description = "Experimental. Posts of an app namespace the instance indexes (`/pub/{namespace}/v1/posts/...`), newest first by `indexed_at` with author/id ties. Never their content: read it from the homeserver at `version_uri`. These posts appear in no other route.",
    params(
        ("namespace" = String, Query, description = "The namespace, e.g. `maps`"),
        ("kind" = Option<String>, Query, description = "A kind of the namespace, e.g. `paid` (1–32 of a-z, 0-9, _)"),
        ("parent" = Option<String>, Query, description = "Only posts whose `parent` names this: a place link (normalised as for tags) or a social post address"),
        ("author" = Option<PubkyId>, Query, description = "Only this author's posts"),
        ("skip" = Option<BoundedSkip<10_000>>, Query, description = "Skip N posts (max 10000)"),
        ("limit" = Option<BoundedLimit<20, 100>>, Query, description = "Retrieve N posts (1–100, default 20)"),
        ("start" = Option<i64>, Query, description = "Newest `indexed_at` (Unix ms) to include"),
        ("end" = Option<i64>, Query, description = "Oldest `indexed_at` (Unix ms) to include"),
    ),
    responses((status=200, body=Vec<NamespacedPostView>, description="Posts, newest first"),
        (status=400, description="Invalid parameters"),
        (status=429, description="Rate limit exceeded", headers(("Retry-After" = u64, description = "Seconds until retry"))),
        (status=500, description="Internal server error")))]
pub async fn stream_namespaced_posts_handler(
    Query(query): Query<NamespacedStreamQuery>,
) -> Result<Json<Vec<NamespacedPostView>>> {
    debug!("GET {STREAM_NAMESPACED_POSTS_ROUTE} {query:?}");
    check_namespace(&query.namespace)?;
    if let Some(kind) = &query.kind {
        if !is_valid_namespaced_kind(kind) {
            return Err(Error::invalid_input(
                "kind must be 1 to 32 characters of a-z, 0-9 and _",
            ));
        }
    }
    let parent = query.parent.as_deref().map(parent_target).transpose()?;
    let filter = NamespacedStreamFilter {
        namespace: query.namespace,
        kind: query.kind,
        author: query.author.map(|author| author.to_string()),
        parent,
        start: query.start,
        end: query.end,
        skip: query.pagination.skip_value(),
        limit: query.pagination.limit_value(),
    };
    Ok(Json(namespaced::stream(&filter).await?))
}

#[utoipa::path(get, path = RESOURCE_NAMESPACED_COUNTS_ROUTE, tag = "Namespaced posts (experimental)",
    description = "Experimental. Per kind, how many posts of the namespace reply to the Resource (`parent` = its link), and the newest of each kind. A Resource no post replies to, or an unknown one, returns empty maps.",
    params(("resource_id" = ResourceId, Path, description = "Resource ID (32-char hex)"),
        ("namespace" = String, Query, description = "The namespace, e.g. `maps`")),
    responses((status=200, body=NamespacedCounts, description="Counts and newest post per kind"),
        (status=400, description="Invalid parameters"),
        (status=429, description="Rate limit exceeded", headers(("Retry-After" = u64, description = "Seconds until retry"))),
        (status=500, description="Internal server error")))]
pub async fn resource_namespaced_counts_handler(
    Path(id): Path<ResourceId>,
    Query(query): Query<NamespacedCountsQuery>,
) -> Result<Json<NamespacedCounts>> {
    debug!("GET {RESOURCE_NAMESPACED_COUNTS_ROUTE} resource_id:{id} {query:?}");
    check_namespace(&query.namespace)?;
    Ok(Json(
        namespaced::counts_for_resource(&id, &query.namespace).await?,
    ))
}

#[utoipa::path(get, path = RESOURCE_BY_URI_NAMESPACED_COUNTS_ROUTE, tag = "Namespaced posts (experimental)",
    description = "Experimental. As `/resource/{resource_id}/namespaced/counts`, for the Resource of a link (the place link the app has), normalised as for tags.",
    params(("uri" = String, Query, description = "The link, e.g. `https://www.openstreetmap.org/node/123`"),
        ("namespace" = String, Query, description = "The namespace, e.g. `maps`")),
    responses((status=200, body=NamespacedCounts, description="Counts and newest post per kind"),
        (status=400, description="Invalid parameters"),
        (status=429, description="Rate limit exceeded", headers(("Retry-After" = u64, description = "Seconds until retry"))),
        (status=500, description="Internal server error")))]
pub async fn resource_by_uri_namespaced_counts_handler(
    Query(query): Query<NamespacedCountsByUriQuery>,
) -> Result<Json<NamespacedCounts>> {
    debug!("GET {RESOURCE_BY_URI_NAMESPACED_COUNTS_ROUTE} {query:?}");
    check_namespace(&query.namespace)?;
    check_uri_length(&query.uri)?;
    let (normalized, _scheme) = normalize_uri(&query.uri).map_err(Error::invalid_input)?;
    Ok(Json(
        namespaced::counts_for_resource(&resource_id(&normalized), &query.namespace).await?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const AUTHOR: &str = "operrr8wsbpr3ue9d4qj41ge1kcc6r7fdiy6o3ugjrrhi4y77rdo";

    #[test]
    fn a_social_post_parent_is_a_post_of_either_epoch() {
        for uri in [
            format!("pubky://{AUTHOR}/pub/social/v1/posts/0034GTJ9NFM00"),
            format!("pubky://{AUTHOR}/pub/pubky.app/posts/0034GTJ9NFM00"),
        ] {
            assert_eq!(
                parent_target(&uri).unwrap(),
                NamespacedTarget::Post {
                    author_id: AUTHOR.into(),
                    post_id: "0034GTJ9NFM00".into()
                },
                "{uri}"
            );
        }
    }

    #[test]
    fn a_place_link_is_its_resource_id() {
        let uri = "https://www.openstreetmap.org/node/123456789";
        let (normalized, _) = normalize_uri(uri).unwrap();
        match parent_target(uri).unwrap() {
            NamespacedTarget::Resource { id, .. } => assert_eq!(id, resource_id(&normalized)),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn namespaces_are_checked() {
        assert!(check_namespace("maps").is_ok());
        for bad in ["", "Maps", "social", "pubky.app", "a/b"] {
            assert!(check_namespace(bad).is_err(), "{bad}");
        }
    }
}
