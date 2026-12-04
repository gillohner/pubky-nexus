//! Namespaced posts (experimental), end to end on a testnet homeserver with Neo4j and Redis:
//! a test key writes posts under `/pub/maps/v1/posts/`, the watcher indexes them with the list
//! `extra_post_namespaces` set, and the reads return them. Their content reaches neither the
//! graph nor Redis, they stay out of every read that predates them, and a DEL removes them.

use super::posts::utils::{
    check_member_global_timeline_user_post, check_member_user_post_timeline,
    check_member_user_replies_timeline, v1_test_user,
};
use super::utils::watcher::{generate_post_id, retrieve_and_handle_event_line, WatcherTest};
use anyhow::Result;
use chrono::Utc;
use deadpool_redis::redis;
use nexus_common::db::{fetch_all_rows_from_graph, get_redis_conn, graph::Query};
use nexus_common::models::event::resource_changes::ResourceChangeKind;
use nexus_common::models::namespaced::{
    self, NamespacedPostView, NamespacedStreamFilter, NamespacedTarget,
};
use nexus_common::models::post::{PostCounts, PostsByContentSearch};
use nexus_common::models::resource::{references, view::ResourceView};
use nexus_common::models::user::UserCounts;
use nexus_common::universal_tag::normalize::{normalize_uri, resource_id};
use nexus_watcher::events::namespaced::set_extra_post_namespaces;
use nexus_watcher::EventProcessorError;
use pubky::{Keypair, ResourcePath};
use pubky_social_specs::legacy_v0::PubkyAppUser;
use serde_json::{json, Value};
use std::sync::LazyLock;
use tokio::sync::{Mutex, MutexGuard};

/// The namespace list is process-wide: these tests set it and hold this lock while they run,
/// so a test that turns it off never interleaves with one that has it on. No other test of
/// this binary writes under `/pub/maps/` or `/pub/acme/`.
static LIST: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

async fn listed(namespaces: &[&str]) -> MutexGuard<'static, ()> {
    let guard = LIST.lock().await;
    set_extra_post_namespaces(&namespaces.iter().map(|s| s.to_string()).collect::<Vec<_>>());
    guard
}

/// A user at `v1`: registered, with a `social/v1` profile.
async fn v1_author(test: &mut WatcherTest, name: &str) -> Result<(Keypair, String)> {
    let key = Keypair::random();
    test.register_user(&key).await?;
    test.put_v1_profile(&key, &v1_test_user(name, "")).await?;
    let author = key.public_key().to_z32();
    Ok((key, author))
}

fn version_path(namespace: &str, post_id: &str, edit_id: &str) -> Result<ResourcePath> {
    Ok(format!("/pub/{namespace}/v1/posts/{post_id}/{edit_id}.json").parse()?)
}

fn post_uri(author: &str, namespace: &str, post_id: &str) -> String {
    format!("pubky://{author}/pub/{namespace}/v1/posts/{post_id}")
}

/// A maps post of `kind` with the document `content`, replying to `place`.
fn maps_post(kind: &str, content: Value, place: &str) -> Value {
    json!({
        "content": content.to_string(),
        "kind": kind,
        "parent": place,
        "embed": null,
        "attachments": [],
    })
}

/// A unique OpenStreetMap place link and its Resource id.
fn place() -> (String, String) {
    let uri = format!(
        "https://www.openstreetmap.org/node/{}",
        Utc::now().timestamp_micros()
    );
    let (normalized, _) = normalize_uri(&uri).unwrap();
    (uri, resource_id(&normalized))
}

fn by_parent(place: &str) -> NamespacedStreamFilter {
    NamespacedStreamFilter {
        namespace: "maps".into(),
        parent: Some(NamespacedTarget::Resource {
            id: resource_id(&normalize_uri(place).unwrap().0),
            uri: place.into(),
            scheme: "https".into(),
        }),
        limit: 100,
        ..Default::default()
    }
}

/// Whether any node or relationship property in the graph contains `marker`, list items included.
async fn graph_contains(marker: &str) -> Result<bool> {
    let query = Query::new(
        "test_marker_scan",
        "CALL () {
             MATCH (n) WHERE any(k IN keys(n) WHERE CASE WHEN valueType(n[k]) STARTS WITH 'LIST' THEN any(x IN n[k] WHERE toString(x) CONTAINS $marker) ELSE toString(n[k]) CONTAINS $marker END) RETURN 1 AS hit
             UNION ALL
             MATCH ()-[r]->() WHERE any(k IN keys(r) WHERE CASE WHEN valueType(r[k]) STARTS WITH 'LIST' THEN any(x IN r[k] WHERE toString(x) CONTAINS $marker) ELSE toString(r[k]) CONTAINS $marker END) RETURN 1 AS hit
         }
         RETURN count(hit) AS hits",
    )
    .param("marker", marker);
    let rows = fetch_all_rows_from_graph(query).await?;
    Ok(rows[0].get::<i64>("hits")? > 0)
}

/// Whether any Redis key, or any value of any type, contains `marker`.
async fn redis_contains(marker: &str) -> Result<bool> {
    let mut conn = get_redis_conn().await?;
    let mut cursor: u64 = 0;
    loop {
        let (next, keys): (u64, Vec<String>) = redis::cmd("SCAN")
            .arg(cursor)
            .arg("COUNT")
            .arg(1000)
            .query_async(&mut conn)
            .await?;
        for key in keys {
            if key.contains(marker) {
                return Ok(true);
            }
            let kind: String = redis::cmd("TYPE").arg(&key).query_async(&mut conn).await?;
            let values: Vec<String> = match kind.as_str() {
                "string" => vec![redis::cmd("GET").arg(&key).query_async(&mut conn).await?],
                "list" => {
                    redis::cmd("LRANGE")
                        .arg(&key)
                        .arg(0)
                        .arg(-1)
                        .query_async(&mut conn)
                        .await?
                }
                "set" => {
                    redis::cmd("SMEMBERS")
                        .arg(&key)
                        .query_async(&mut conn)
                        .await?
                }
                "zset" => {
                    redis::cmd("ZRANGE")
                        .arg(&key)
                        .arg(0)
                        .arg(-1)
                        .query_async(&mut conn)
                        .await?
                }
                "hash" => {
                    redis::cmd("HGETALL")
                        .arg(&key)
                        .query_async(&mut conn)
                        .await?
                }
                "ReJSON-RL" => {
                    let json: Option<String> = redis::cmd("JSON.GET")
                        .arg(&key)
                        .query_async(&mut conn)
                        .await?;
                    json.into_iter().collect()
                }
                _ => Vec::new(),
            };
            if values.iter().any(|value| value.contains(marker)) {
                return Ok(true);
            }
        }
        if next == 0 {
            return Ok(false);
        }
        cursor = next;
    }
}

/// The one end-to-end test: a post of each `maps` kind, indexed, read back by filter, with no
/// content anywhere in Neo4j or Redis and nothing in the reads that predate namespaced posts;
/// then each DEL removes its post, and the last one the Resource.
#[tokio_shared_rt::test(shared)]
async fn every_maps_kind_is_indexed_read_by_filter_never_stored_and_deleted() -> Result<()> {
    let _list = listed(&["maps"]).await;
    let mut test = WatcherTest::setup(None).await?;
    let (key, author) = v1_author(&mut test, "Maps typed posts").await?;
    let (place, rid) = place();
    let marker = format!("tp1204marker{}", Utc::now().timestamp_micros());
    let now = Utc::now().timestamp_micros();
    let week = 7 * 24 * 3600 * 1_000_000_i64;
    let documents = [
        ("paid", json!({"method": "lightning", "x_marker": marker})),
        (
            "condition",
            json!({"subject": "water", "state": "dry", "note": marker, "expires_at": now + week}),
        ),
        (
            "found",
            json!({"taxon": "Cantharellus cibarius", "common": marker, "count": 3}),
        ),
        ("access", json!({"entrance": "ramp", "note": marker})),
        ("review", json!({"rating": 4, "text": marker})),
    ];
    let mut written = Vec::new();
    for (kind, document) in documents {
        let id = generate_post_id();
        let path = version_path("maps", &id, &id)?;
        test.put(&key, &path, &maps_post(kind, document, &place))
            .await?;
        written.push((kind, id, path));
    }

    // The filter read returns each, newest first, with no content.
    let posts = namespaced::stream(&by_parent(&place)).await?;
    let kinds: Vec<&str> = posts.iter().map(|post| post.kind.as_str()).collect();
    assert_eq!(kinds, ["review", "access", "found", "condition", "paid"]);
    for (kind, id, _) in &written {
        let post = posts.iter().find(|post| &post.kind == kind).unwrap();
        assert_eq!(
            post,
            &NamespacedPostView {
                id: id.clone(),
                author: author.clone(),
                namespace: "maps".into(),
                kind: kind.to_string(),
                uri: post_uri(&author, "maps", id),
                edit_id: id.clone(),
                version_uri: format!("{}/{id}.json", post_uri(&author, "maps", id)),
                parent: Some(place.clone()),
                embed: None,
                indexed_at: post.indexed_at,
            }
        );
        let props = namespaced::stored_properties(&post.uri).await?.unwrap();
        assert!(!props.contains_key("content"), "{props:?}");
    }
    let paid = namespaced::stream(&NamespacedStreamFilter {
        kind: Some("paid".into()),
        author: Some(author.clone()),
        ..by_parent(&place)
    })
    .await?;
    assert_eq!(paid.len(), 1);
    assert_eq!(paid[0].id, written[0].1);
    let counts = namespaced::counts_for_resource(&rid, "maps").await?;
    assert_eq!(
        counts.counts.into_iter().collect::<Vec<_>>(),
        [
            ("access".to_string(), 1),
            ("condition".to_string(), 1),
            ("found".to_string(), 1),
            ("paid".to_string(), 1),
            ("review".to_string(), 1)
        ]
    );
    assert_eq!(counts.latest["paid"].id, written[0].1);

    // No content, nor any member of a document, anywhere; and nothing in Redis names a
    // namespaced post at all (no cache, no event line for `/events`).
    assert!(!graph_contains(&marker).await?, "the graph holds content");
    assert!(!redis_contains(&marker).await?, "Redis holds content");
    for (_, id, _) in &written {
        assert!(
            !redis_contains(&format!("/pub/maps/v1/posts/{id}")).await?,
            "Redis names a namespaced post"
        );
    }

    // Out of every read that predates namespaced posts.
    let counts = UserCounts::get_by_id(&author).await?.unwrap();
    assert_eq!((counts.posts, counts.replies), (0, 0), "user counts");
    for (_, id, _) in &written {
        assert_eq!(
            (
                check_member_global_timeline_user_post(&author, id).await?,
                check_member_user_post_timeline(&author, id).await?,
                check_member_user_replies_timeline(&author, id).await?,
            ),
            (None, None, None),
            "post streams"
        );
    }
    assert!(
        ResourceView::get_by_id(&rid, None, None, None, None)
            .await?
            .is_none(),
        "a Resource only namespaced posts name is no Resource view"
    );
    assert!(!references::exists(&rid).await?);
    assert!(references::posts(&rid, ResourceChangeKind::Reply, 0, 10)
        .await?
        .is_empty());
    assert!(PostsByContentSearch::search(&marker, None, None, 0, 10)
        .await?
        .is_empty());

    // A DEL removes each; the last one the Resource too.
    for (_, _, path) in &written {
        test.del(&key, path).await?;
    }
    assert!(namespaced::stream(&by_parent(&place)).await?.is_empty());
    for (_, id, _) in &written {
        assert_eq!(
            namespaced::stored_properties(&post_uri(&author, "maps", id)).await?,
            None
        );
    }
    let resource_left = fetch_all_rows_from_graph(
        Query::new(
            "test_resource",
            "MATCH (r:Resource {id: $id}) RETURN r.id AS id",
        )
        .param("id", rid.as_str()),
    )
    .await?;
    assert!(resource_left.is_empty(), "the orphan Resource is deleted");

    // The scans find content that is stored: a social post's.
    let social_id = generate_post_id();
    let social: ResourcePath =
        format!("/pub/social/v1/posts/{social_id}/{social_id}.json").parse()?;
    test.put(&key, &social, &json!({"kind": "note", "content": marker}))
        .await?;
    assert!(
        graph_contains(&marker).await?,
        "the graph scan finds content"
    );
    assert!(
        redis_contains(&marker).await?,
        "the Redis scan finds content"
    );
    Ok(())
}

/// With the list empty, as upstream, a maps post is another app's object: nothing is indexed.
#[tokio_shared_rt::test(shared)]
async fn an_empty_list_indexes_no_namespaced_post() -> Result<()> {
    let _list = listed(&[]).await;
    let mut test = WatcherTest::setup(None).await?;
    let (key, author) = v1_author(&mut test, "Maps off").await?;
    let (place, rid) = place();
    let id = generate_post_id();
    let path = version_path("maps", &id, &id)?;
    test.put(
        &key,
        &path,
        &maps_post("review", json!({"rating": 5}), &place),
    )
    .await?;
    let line = format!("PUT pubky://{author}{path}");
    retrieve_and_handle_event_line(
        &line,
        &test.homeserver_id,
        test.event_processor_runner.event_handler.clone(),
    )
    .await?;
    assert_eq!(
        namespaced::stored_properties(&post_uri(&author, "maps", &id)).await?,
        None
    );
    assert!(namespaced::stream(&by_parent(&place)).await?.is_empty());
    assert!(namespaced::counts_for_resource(&rid, "maps")
        .await?
        .counts
        .is_empty());
    Ok(())
}

/// The head (greatest edit id) wins whatever order versions arrive in; a DEL of the head falls
/// back to the next version, and the post goes with its last one.
#[tokio_shared_rt::test(shared)]
async fn the_head_wins_and_a_del_falls_back_to_the_next_version() -> Result<()> {
    let _list = listed(&["maps"]).await;
    let mut test = WatcherTest::setup(None).await?;
    let (key, author) = v1_author(&mut test, "Maps versions").await?;
    let handler = test.event_processor_runner.event_handler.clone();
    let (first_place, first_rid) = place();
    let (second_place, second_rid) = place();
    let id = generate_post_id();
    let uri = post_uri(&author, "maps", &id);
    let v1 = version_path("maps", &id, &id)?;
    test.put(
        &key,
        &v1,
        &maps_post("review", json!({"rating": 2}), &first_place),
    )
    .await?;
    let e2 = generate_post_id();
    let v2 = version_path("maps", &id, &e2)?;
    test.put(
        &key,
        &v2,
        &maps_post("review", json!({"rating": 3}), &second_place),
    )
    .await?;
    let e3 = generate_post_id();
    let v3 = version_path("maps", &id, &e3)?;
    test.put(
        &key,
        &v3,
        &maps_post("paid", json!({"method": "onchain"}), &second_place),
    )
    .await?;
    let head = |posts: Vec<NamespacedPostView>| {
        posts
            .into_iter()
            .find(|post| post.uri == uri)
            .map(|post| (post.edit_id, post.kind, post.parent))
    };
    let all = NamespacedStreamFilter {
        namespace: "maps".into(),
        author: Some(author.clone()),
        limit: 100,
        ..Default::default()
    };
    assert_eq!(
        head(namespaced::stream(&all).await?),
        Some((e3.clone(), "paid".into(), Some(second_place.clone())))
    );
    // An older version delivered again (a retry) does not overwrite the head.
    retrieve_and_handle_event_line(
        &format!("PUT pubky://{author}{v2}"),
        &test.homeserver_id,
        handler.clone(),
    )
    .await?;
    retrieve_and_handle_event_line(
        &format!("PUT pubky://{author}{v1}"),
        &test.homeserver_id,
        handler.clone(),
    )
    .await?;
    assert_eq!(
        head(namespaced::stream(&all).await?),
        Some((e3.clone(), "paid".into(), Some(second_place.clone())))
    );
    assert!(namespaced::counts_for_resource(&first_rid, "maps")
        .await?
        .counts
        .is_empty());

    // DEL of the head: the next version is the head, without a fetch.
    test.del(&key, &v3).await?;
    assert_eq!(
        head(namespaced::stream(&all).await?),
        Some((e2.clone(), "review".into(), Some(second_place.clone())))
    );
    test.del(&key, &v2).await?;
    assert_eq!(
        head(namespaced::stream(&all).await?),
        Some((id.clone(), "review".into(), Some(first_place.clone())))
    );
    assert_eq!(
        namespaced::counts_for_resource(&first_rid, "maps")
            .await?
            .counts["review"],
        1
    );
    assert!(namespaced::counts_for_resource(&second_rid, "maps")
        .await?
        .counts
        .is_empty());
    // A DEL of a version already gone changes nothing and is acknowledged.
    retrieve_and_handle_event_line(
        &format!("DEL pubky://{author}{v3}"),
        &test.homeserver_id,
        handler.clone(),
    )
    .await?;
    test.del(&key, &v1).await?;
    assert_eq!(head(namespaced::stream(&all).await?), None);
    assert_eq!(namespaced::stored_properties(&uri).await?, None);
    Ok(())
}

/// A maps post the specs reject (an unknown kind, a bad document) is dropped, never retried; a
/// listed namespace the specs do not know is checked against the envelope rules only.
#[tokio_shared_rt::test(shared)]
async fn invalid_posts_are_dropped_and_an_unknown_namespace_is_opaque() -> Result<()> {
    let _list = listed(&["maps", "acme"]).await;
    let mut test = WatcherTest::setup(None).await?;
    let (key, author) = v1_author(&mut test, "Maps invalid").await?;
    let handler = test.event_processor_runner.event_handler.clone();
    let (place, _) = place();
    for (namespace, body) in [
        ("maps", maps_post("rumour", json!({"rating": 4}), &place)),
        ("maps", maps_post("paid", json!({"method": "cash"}), &place)),
        ("maps", maps_post("review", json!({"rating": 9}), &place)),
        ("acme", maps_post("Not-A-Kind", json!({}), &place)),
    ] {
        let id = generate_post_id();
        let path = version_path(namespace, &id, &id)?;
        test.put(&key, &path, &body).await?;
        let result = retrieve_and_handle_event_line(
            &format!("PUT pubky://{author}{path}"),
            &test.homeserver_id,
            handler.clone(),
        )
        .await;
        assert!(
            matches!(result, Err(EventProcessorError::SpecValidation(_))),
            "{namespace} {body}: {result:?}"
        );
        assert_eq!(
            namespaced::stored_properties(&post_uri(&author, namespace, &id)).await?,
            None
        );
    }
    // Any kind of the right form, any content: indexed by its kind, content unread.
    let id = generate_post_id();
    test.put(
        &key,
        &version_path("acme", &id, &id)?,
        &json!({"content": "not even json", "kind": "listing", "parent": place, "attachments": []}),
    )
    .await?;
    let posts = namespaced::stream(&NamespacedStreamFilter {
        namespace: "acme".into(),
        author: Some(author.clone()),
        limit: 10,
        ..Default::default()
    })
    .await?;
    assert_eq!(
        posts.iter().map(|p| p.kind.as_str()).collect::<Vec<_>>(),
        ["listing"]
    );
    Ok(())
}

/// A namespaced post is a `v1`-format write: a user Nexus reads through `pubky.app` has it
/// ignored, as their `social/v1` writes are. Their flip makes the next one count.
#[tokio_shared_rt::test(shared)]
async fn a_v0_users_namespaced_post_is_ignored_as_a_social_v1_write() -> Result<()> {
    let _list = listed(&["maps"]).await;
    let mut test = WatcherTest::setup(None).await?;
    let key = Keypair::random();
    let author = test
        .create_user(
            &key,
            &PubkyAppUser {
                bio: None,
                image: None,
                links: None,
                name: "Maps v0".into(),
                status: None,
            },
        )
        .await?;
    let (place, _) = place();
    let id = generate_post_id();
    test.put(
        &key,
        &version_path("maps", &id, &id)?,
        &maps_post("review", json!({"rating": 5}), &place),
    )
    .await?;
    assert_eq!(
        namespaced::stored_properties(&post_uri(&author, "maps", &id)).await?,
        None
    );
    test.put_v1_profile(&key, &v1_test_user("Maps v1 now", ""))
        .await?;
    let next = generate_post_id();
    test.put(
        &key,
        &version_path("maps", &next, &next)?,
        &maps_post("review", json!({"rating": 5}), &place),
    )
    .await?;
    assert!(
        namespaced::stored_properties(&post_uri(&author, "maps", &next))
            .await?
            .is_some()
    );
    Ok(())
}

/// A namespaced reply to a social post gets its own edge: the post's reply count, its replies
/// and its author's notifications do not change.
#[tokio_shared_rt::test(shared)]
async fn a_namespaced_reply_to_a_social_post_leaves_the_post_unchanged() -> Result<()> {
    let _list = listed(&["maps"]).await;
    let mut test = WatcherTest::setup(None).await?;
    let (key, author) = v1_author(&mut test, "Maps reply").await?;
    let parent_id = generate_post_id();
    let parent: ResourcePath =
        format!("/pub/social/v1/posts/{parent_id}/{parent_id}.json").parse()?;
    test.put(
        &key,
        &parent,
        &json!({"kind": "note", "content": "a social post"}),
    )
    .await?;
    let before = serde_json::to_value(PostCounts::get_by_id(&author, &parent_id).await?)?;
    let parent_uri = format!("pubky://{author}/pub/social/v1/posts/{parent_id}");
    let id = generate_post_id();
    test.put(
        &key,
        &version_path("maps", &id, &id)?,
        &maps_post("review", json!({"rating": 5}), &parent_uri),
    )
    .await?;
    let posts = namespaced::stream(&NamespacedStreamFilter {
        namespace: "maps".into(),
        parent: Some(NamespacedTarget::Post {
            author_id: author.clone(),
            post_id: parent_id.clone(),
        }),
        limit: 10,
        ..Default::default()
    })
    .await?;
    assert_eq!(posts.len(), 1);
    assert_eq!(posts[0].id, id);
    let after = serde_json::to_value(PostCounts::get_by_id(&author, &parent_id).await?)?;
    assert_eq!(before, after, "the social post's counts");
    let counts = UserCounts::get_by_id(&author).await?.unwrap();
    assert_eq!((counts.posts, counts.replies), (1, 0));
    Ok(())
}
