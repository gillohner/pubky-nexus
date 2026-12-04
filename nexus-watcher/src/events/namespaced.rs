//! Namespaced posts (experimental): posts an app writes under its own namespace,
//! `/pub/{namespace}/v1/posts/{postId}/{editId}[-{label}].json`, indexed only for the
//! namespaces the operator lists in `[watcher] extra_post_namespaces`.
//!
//! An unlisted namespace's path routes exactly as before (another app's object). A listed
//! namespace's post version routes to [`NamespacedPostPath`], is validated by the spec crate's
//! `NamespacedPost` reader (`maps` with its kind set, a namespace it does not know with the
//! envelope rules only), and reaches the handler as a [`NamespacedPostInput`], which carries the
//! kind and references and never the content.

use crate::errors::EventProcessorError;
use crate::events::inputs::Reference;
use crate::events::route::resolve_reference;
use pubky_social_specs::{
    epoch_segment, validate_timestamp_id_format, NamespacedPost, NamespacedPostBody, ParsedUri,
    PubkyId, Resource, Visibility,
};
use std::sync::RwLock;

/// The namespaces whose posts are indexed: set once at watcher start from the config.
static EXTRA_POST_NAMESPACES: RwLock<Vec<String>> = RwLock::new(Vec::new());

/// Sets the namespaces whose posts the watcher indexes. Event parsing has no config in scope
/// (the feed line, the stream event and the retry re-parse share one static parse), so the
/// list is process-wide; the watcher sets it from `[watcher] extra_post_namespaces` before it
/// reads any event. Empty, the default, indexes none.
pub fn set_extra_post_namespaces(namespaces: &[String]) {
    let mut list = EXTRA_POST_NAMESPACES
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *list = namespaces.to_vec();
}

/// Held by every test that sets the list: `cargo test` runs a crate's tests as threads of one
/// process, which share it.
#[cfg(test)]
pub(crate) static TEST_LIST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Sets the list for a test and holds it until the guard drops.
#[cfg(test)]
pub(crate) fn listed_for_test(namespaces: &[&str]) -> std::sync::MutexGuard<'static, ()> {
    let guard = TEST_LIST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    set_extra_post_namespaces(&namespaces.iter().map(|s| s.to_string()).collect::<Vec<_>>());
    guard
}

/// Whether the watcher indexes the posts of `namespace`.
pub fn is_listed(namespace: &str) -> bool {
    EXTRA_POST_NAMESPACES
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .iter()
        .any(|listed| listed == namespace)
}

/// The address of one stored version of a namespaced post, in a listed namespace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamespacedPostPath {
    pub user_id: PubkyId,
    pub namespace: String,
    pub post_id: String,
    pub edit_id: String,
    /// The optional readable `-{label}` of the version file name.
    pub label: Option<String>,
}

impl NamespacedPostPath {
    /// Reads `uri` as a public post version of a listed namespace; `None` for anything else, a
    /// private path, an unlisted namespace or another resource of a listed one included, which
    /// then routes as it did before namespaced posts.
    ///
    /// The ids are checked for form only, and an edit id must not be older than its post id;
    /// the spec reader checks the rest once the bytes are fetched.
    pub fn parse(uri: &str) -> Option<Self> {
        let parsed = ParsedUri::try_from(uri).ok()?;
        if parsed.visibility != Visibility::Public {
            return None;
        }
        let Resource::Foreign {
            namespace,
            version: Some(version),
            rest,
        } = parsed.resource
        else {
            return None;
        };
        if version != epoch_segment() || !is_listed(&namespace) {
            return None;
        }
        let [posts, post_id, leaf] = rest.as_slice() else {
            return None;
        };
        if posts != "posts" {
            return None;
        }
        let stem = leaf.strip_suffix(".json")?;
        let (edit_id, label) = match stem.split_once('-') {
            Some((edit_id, label)) => (edit_id, Some(label.to_string())),
            None => (stem, None),
        };
        validate_timestamp_id_format(post_id).ok()?;
        validate_timestamp_id_format(edit_id).ok()?;
        if edit_id.as_bytes() < post_id.as_bytes() {
            return None;
        }
        if label.as_deref().is_some_and(|label| {
            label.is_empty()
                || !label
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        }) {
            return None;
        }
        Some(Self {
            user_id: parsed.user_id,
            namespace,
            post_id: post_id.clone(),
            edit_id: edit_id.to_string(),
            label,
        })
    }

    /// The post's versionless address, `pubky://{user}/pub/{namespace}/v1/posts/{postId}`:
    /// every version of the post is one node, keyed by it.
    pub fn post_uri(&self) -> String {
        format!(
            "pubky://{}/pub/{}/{}/posts/{}",
            self.user_id,
            self.namespace,
            epoch_segment(),
            self.post_id
        )
    }

    /// The address of this version's file, the one this path was read from when canonical.
    pub fn version_uri(&self) -> String {
        let leaf = match &self.label {
            Some(label) => format!("{}-{label}.json", self.edit_id),
            None => format!("{}.json", self.edit_id),
        };
        format!("{}/{leaf}", self.post_uri())
    }
}

/// What the handler gets of a namespaced post version: its kind and references, resolved as a
/// social post's are. Never its content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamespacedPostInput {
    pub kind: String,
    pub parent: Option<Reference>,
    pub embed: Option<Reference>,
}

/// Reads the version at `path`, stored under `event_uri`, from its fetched `bytes` with the
/// spec crate's namespaced post reader, and keeps the kind and references. The content is
/// validated for a namespace the crate knows and then dropped; a namespace it does not know
/// is checked against the envelope rules only.
///
/// A rejection is [`EventProcessorError::SpecValidation`], never retried.
pub fn translate_put(
    event_uri: &str,
    path: &NamespacedPostPath,
    bytes: &[u8],
) -> Result<NamespacedPostInput, EventProcessorError> {
    // The reader's message can quote the document (an enum value, a JSON type), and errors
    // reach logs and traces: only the namespace and the kind as written are kept.
    let post = NamespacedPost::from_path_and_bytes(event_uri, bytes).map_err(|_| {
        EventProcessorError::SpecValidation(format!(
            "Validation Error: namespaced post {event_uri} rejected by the `{}` rules (kind {})",
            path.namespace,
            written_kind(bytes)
        ))
    })?;
    // The reader parsed the same address the router did; a mismatch is a pipeline bug.
    if post.namespace != path.namespace || post.id != path.post_id || post.edit_id != path.edit_id {
        return Err(EventProcessorError::InvalidEventLine(format!(
            "Namespaced post {event_uri} read as {}/{}/{}",
            post.namespace, post.id, post.edit_id
        )));
    }
    // Only a namespace of its own: a `social` body never reaches here (`social` cannot be
    // listed), and a future body the crate adds is refused until Nexus maps it.
    if !matches!(
        post.body,
        NamespacedPostBody::Maps(_) | NamespacedPostBody::Opaque(_)
    ) {
        return Err(EventProcessorError::SpecValidation(format!(
            "Namespaced post {event_uri} is not of an app namespace"
        )));
    }
    Ok(NamespacedPostInput {
        kind: post.kind().to_string(),
        parent: post.parent().map(resolve_reference),
        embed: post.embed().map(resolve_reference),
    })
}

/// The `kind` the bytes carry when it has the form of a kind, else `?`: never content.
fn written_kind(bytes: &[u8]) -> String {
    serde_json::from_slice::<serde_json::Value>(bytes)
        .ok()
        .and_then(|value| value.get("kind")?.as_str().map(str::to_string))
        .filter(|kind| pubky_social_specs::is_valid_namespaced_kind(kind))
        .unwrap_or_else(|| "?".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) const USER: &str = "operrr8wsbpr3ue9d4qj41ge1kcc6r7fdiy6o3ugjrrhi4y77rdo";
    /// A post id, and an edit id after it.
    pub(crate) const POST_ID: &str = "0034GTJ9NFM00";
    pub(crate) const EDIT_ID: &str = "0034GTJ9NFM02";

    fn version_uri(namespace: &str, leaf: &str) -> String {
        format!("pubky://{USER}/pub/{namespace}/v1/posts/{POST_ID}/{leaf}")
    }

    #[test]
    fn parses_a_listed_post_version_and_renders_it_back() {
        let _list = listed_for_test(&["maps"]);
        for leaf in [
            format!("{POST_ID}.json"),
            format!("{EDIT_ID}.json"),
            format!("{EDIT_ID}-cafe-zurich.json"),
        ] {
            let uri = version_uri("maps", &leaf);
            let path = NamespacedPostPath::parse(&uri).unwrap_or_else(|| panic!("{uri}"));
            assert_eq!(path.namespace, "maps");
            assert_eq!(path.post_id, POST_ID);
            assert_eq!(path.user_id.to_string(), USER);
            assert_eq!(path.version_uri(), uri);
            assert_eq!(
                path.post_uri(),
                format!("pubky://{USER}/pub/maps/v1/posts/{POST_ID}")
            );
        }
    }

    #[test]
    fn anything_else_is_not_a_namespaced_post() {
        let _list = listed_for_test(&["maps"]);
        let cases = [
            // Not listed
            version_uri("shop", &format!("{POST_ID}.json")),
            // Private
            format!("pubky://{USER}/priv/maps/v1/posts/{POST_ID}/{POST_ID}.json"),
            // Versionless, other resources, other epochs
            format!("pubky://{USER}/pub/maps/v1/posts/{POST_ID}"),
            format!("pubky://{USER}/pub/maps/v1/places/{POST_ID}/{POST_ID}.json"),
            format!("pubky://{USER}/pub/maps/v2/posts/{POST_ID}/{POST_ID}.json"),
            format!("pubky://{USER}/pub/maps/posts/{POST_ID}.json"),
            format!("pubky://{USER}/pub/maps/tags/{POST_ID}"),
            // Bad ids and leaves
            version_uri("maps", "0034GTJ9NFM0.json"),
            version_uri("maps", POST_ID),
            version_uri("maps", "0034GTJ9NFKZZ.json"),
            version_uri("maps", &format!("{EDIT_ID}-Cafe.json")),
            version_uri("maps", &format!("{EDIT_ID}-.json")),
            // Nexus's own namespaces are never namespaced posts
            format!("pubky://{USER}/pub/social/v1/posts/{POST_ID}/{POST_ID}.json"),
        ];
        for uri in cases {
            assert_eq!(NamespacedPostPath::parse(&uri), None, "{uri}");
        }
    }

    #[test]
    fn an_empty_list_indexes_no_namespace() {
        let _list = listed_for_test(&[]);
        assert_eq!(
            NamespacedPostPath::parse(&version_uri("maps", &format!("{POST_ID}.json"))),
            None
        );
        assert!(!is_listed("maps"));
    }
}
