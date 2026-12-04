//! Indexes namespaced posts (experimental): see `nexus_common::models::namespaced` for what the
//! graph holds and [`crate::events::namespaced`] for which events reach here.
//!
//! Every version's kind and references (never its content) are kept on the node. The head, the
//! version with the greatest edit id, sets the node's kind and its `parent`/`embed` edges,
//! whatever order the versions arrive in. A DEL drops one version; the node and its edges go
//! with the last one. Nothing is cached in Redis, and nothing is notified, counted or added to
//! any stream that predates namespaced posts.

use crate::events::handlers::post::lock_post;
use crate::events::handlers::utils::bounded;
use crate::events::inputs::{Reference, ReferenceTarget};
use crate::events::namespaced::{NamespacedPostInput, NamespacedPostPath};
use crate::events::route::resolve_reference;
use crate::events::EventProcessorError;
use chrono::Utc;
use nexus_common::db::OperationOutcome;
use nexus_common::models::namespaced::{
    self, NamespacedPostWrite, NamespacedTarget, NamespacedVersion, NamespacedVersions,
};
use nexus_common::universal_tag::normalize::{normalize_uri, resource_id};
use tracing::debug;

/// The lock of one namespaced post: the post locks, under a key no social post id can take.
async fn lock(path: &NamespacedPostPath) -> tokio::sync::MutexGuard<'static, ()> {
    lock_post(
        path.user_id.as_ref(),
        &format!("{}/{}", path.namespace, path.post_id),
    )
    .await
}

/// Indexes a PUT of the version at `path`.
///
/// A parent that is a file, a profile or a tag is refused as for a social post
/// ([`EventProcessorError::UnsupportedTarget`], never retried). An author or a post parent or
/// embed Nexus has not indexed yet is a missing dependency, retried as a social post's is.
pub async fn sync_put(
    path: NamespacedPostPath,
    post: NamespacedPostInput,
) -> Result<(), EventProcessorError> {
    reject_unsupported_parent(post.parent.as_ref())?;
    let _lock = lock(&path).await;
    let uri = path.post_uri();
    let stored = namespaced::get_versions(&uri).await?;
    let version = NamespacedVersion {
        kind: post.kind,
        parent: post.parent.map(|parent| parent.uri),
        embed: post.embed.map(|embed| embed.uri),
        label: path.label.clone(),
    };
    if stored
        .as_ref()
        .is_some_and(|versions| versions.get(&path.edit_id) == Some(&version))
    {
        debug!(%uri, edit_id = %path.edit_id, "Namespaced post version already indexed");
        return Ok(());
    }
    let mut versions = stored.unwrap_or_default();
    versions.insert(path.edit_id.clone(), version);
    write_head(&path, versions).await
}

/// Indexes a DEL of the version at `path`: the version goes, and the post with its last one.
/// [`EventProcessorError::SkipIndexing`] when the post or the version is not indexed.
pub async fn del(path: NamespacedPostPath) -> Result<(), EventProcessorError> {
    let _lock = lock(&path).await;
    let uri = path.post_uri();
    let Some(mut versions) = namespaced::get_versions(&uri).await? else {
        return Err(EventProcessorError::SkipIndexing);
    };
    if versions.remove(&path.edit_id).is_none() {
        return Err(EventProcessorError::SkipIndexing);
    }
    if versions.is_empty() {
        debug!(%uri, "Deleting namespaced post with its last version");
        namespaced::delete(&uri).await?;
        return Ok(());
    }
    write_head(&path, versions).await
}

/// Writes `versions` with the newest as the head over the post's node and edges.
async fn write_head(
    path: &NamespacedPostPath,
    versions: NamespacedVersions,
) -> Result<(), EventProcessorError> {
    let (edit_id, head) = versions
        .last_key_value()
        .map(|(edit_id, head)| (edit_id.clone(), head.clone()))
        .ok_or_else(|| EventProcessorError::generic("a namespaced post without a version"))?;
    // The head's references, resolved again from the addresses kept: the same address
    // resolves to the same target.
    let parent = head.parent.as_deref().map(resolve_reference);
    let embed = head.embed.as_deref().map(resolve_reference);
    let head_path = NamespacedPostPath {
        edit_id: edit_id.clone(),
        label: head.label.clone(),
        ..path.clone()
    };
    let write = NamespacedPostWrite {
        author_id: path.user_id.to_string(),
        namespace: path.namespace.clone(),
        post_id: path.post_id.clone(),
        uri: path.post_uri(),
        edit_id,
        version_uri: head_path.version_uri(),
        parent_target: target(parent.as_ref()),
        embed_target: target(embed.as_ref()),
        head,
        versions,
        at: Utc::now().timestamp_millis(),
    };
    match namespaced::put(&write).await? {
        OperationOutcome::Updated | OperationOutcome::CreatedOrDeleted => Ok(()),
        OperationOutcome::MissingDependency => {
            let mut dependencies: Vec<String> = [parent, embed]
                .into_iter()
                .flatten()
                .filter(|reference| matches!(reference.target, ReferenceTarget::Post(_)))
                .map(|reference| reference.uri)
                .collect();
            if dependencies.is_empty() {
                dependencies.push(write.author_id);
            }
            Err(EventProcessorError::missing_dependencies(dependencies))
        }
    }
}

/// What a resolved reference becomes in the graph, as for a social post: a post edge, a
/// Resource edge for another scheme's URL or another app's object, else none.
fn target(reference: Option<&Reference>) -> NamespacedTarget {
    let Some(reference) = reference else {
        return NamespacedTarget::None;
    };
    match &reference.target {
        ReferenceTarget::Post(key) => NamespacedTarget::Post {
            author_id: key.owner_id.to_string(),
            post_id: key.resource_id.clone(),
        },
        ReferenceTarget::Foreign => match normalize_uri(&reference.uri) {
            Ok((uri, scheme)) => NamespacedTarget::Resource {
                id: resource_id(&uri),
                uri,
                scheme,
            },
            Err(_) => NamespacedTarget::None,
        },
        ReferenceTarget::User(_)
        | ReferenceTarget::File(_)
        | ReferenceTarget::Tag { .. }
        | ReferenceTarget::Other => NamespacedTarget::None,
    }
}

/// Refuses a parent that is a file, a profile or a tag, as a social post's.
fn reject_unsupported_parent(parent: Option<&Reference>) -> Result<(), EventProcessorError> {
    match parent {
        Some(Reference {
            uri,
            target:
                target @ (ReferenceTarget::File(_)
                | ReferenceTarget::User(_)
                | ReferenceTarget::Tag { .. }),
        }) => Err(EventProcessorError::UnsupportedTarget(format!(
            "The replied resource {} is not a Post, instead is: {}",
            bounded(uri),
            bounded(&format!("{target:?}"))
        ))),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reference(uri: &str) -> Reference {
        resolve_reference(uri)
    }

    #[test]
    fn a_place_link_is_a_resource_with_the_tag_id() {
        let uri = "https://www.openstreetmap.org/node/123456789";
        let (normalized, scheme) = normalize_uri(uri).unwrap();
        assert_eq!(
            target(Some(&reference(uri))),
            NamespacedTarget::Resource {
                id: resource_id(&normalized),
                uri: normalized,
                scheme,
            }
        );
    }

    #[test]
    fn a_social_post_is_a_post_target() {
        let author = "operrr8wsbpr3ue9d4qj41ge1kcc6r7fdiy6o3ugjrrhi4y77rdo";
        let uri = format!("pubky://{author}/pub/social/v1/posts/0034GTJ9NFM00");
        assert_eq!(
            target(Some(&reference(&uri))),
            NamespacedTarget::Post {
                author_id: author.into(),
                post_id: "0034GTJ9NFM00".into(),
            }
        );
    }

    #[test]
    fn a_profile_parent_is_refused_and_no_parent_is_no_target() {
        let author = "operrr8wsbpr3ue9d4qj41ge1kcc6r7fdiy6o3ugjrrhi4y77rdo";
        let profile = reference(&format!("pubky://{author}/pub/social/v1/profile.json"));
        assert!(matches!(
            reject_unsupported_parent(Some(&profile)),
            Err(EventProcessorError::UnsupportedTarget(_))
        ));
        assert_eq!(target(None), NamespacedTarget::None);
        assert_eq!(target(Some(&profile)), NamespacedTarget::None);
    }
}
