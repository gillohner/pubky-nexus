//! The experimental namespaced post reads: `GET /v1/stream/posts/namespaced` and the per-kind
//! counts of a Resource, by id and by URI. The posts are written through the model the watcher
//! writes with; the routes return them filtered, never with content, and the reads that predate
//! namespaced posts do not see them.

use crate::utils::{get_request, host_url, invalid_get_request, server::TestServiceServer};
use anyhow::Result;
use axum::http::StatusCode;
use nexus_common::db::{get_neo4j_graph, graph::Query};
use nexus_common::models::namespaced::{
    self, NamespacedPostWrite, NamespacedTarget, NamespacedVersion, NamespacedVersions,
};
use nexus_common::universal_tag::normalize::{normalize_uri, resource_id};
use serde_json::{json, Value};

fn encode(uri: &str) -> String {
    uri.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// Writes a namespaced post of `kind` replying to `place` through the watcher's model.
async fn write(author: &str, post_id: &str, kind: &str, place: &str, at: i64) -> Result<()> {
    let (normalized, scheme) = normalize_uri(place).map_err(anyhow::Error::msg)?;
    let uri = format!("pubky://{author}/pub/maps/v1/posts/{post_id}");
    let head = NamespacedVersion {
        kind: kind.into(),
        parent: Some(place.into()),
        embed: None,
        label: None,
    };
    let mut versions = NamespacedVersions::new();
    versions.insert(post_id.into(), head.clone());
    namespaced::put(&NamespacedPostWrite {
        author_id: author.into(),
        namespace: "maps".into(),
        post_id: post_id.into(),
        uri: uri.clone(),
        edit_id: post_id.into(),
        version_uri: format!("{uri}/{post_id}.json"),
        head,
        parent_target: NamespacedTarget::Resource {
            id: resource_id(&normalized),
            uri: normalized,
            scheme,
        },
        embed_target: NamespacedTarget::None,
        versions,
        at,
    })
    .await?;
    Ok(())
}

fn kinds(body: &Value) -> Vec<&str> {
    body.as_array()
        .expect("an array")
        .iter()
        .map(|post| post["kind"].as_str().unwrap())
        .collect()
}

/// No member named `content` at any depth.
fn has_content(value: &Value) -> bool {
    match value {
        Value::Object(map) => map
            .iter()
            .any(|(key, value)| key == "content" || has_content(value)),
        Value::Array(items) => items.iter().any(has_content),
        _ => false,
    }
}

#[tokio_shared_rt::test(shared)]
async fn namespaced_reads_filter_count_and_stay_out_of_resource_reads() -> Result<()> {
    TestServiceServer::get_test_server().await;
    let mut authors = [(); 2].map(|_| pubky::Keypair::random().public_key().to_z32());
    authors.sort();
    let stamp = chrono::Utc::now().timestamp_micros();
    let place = format!("https://www.openstreetmap.org/node/{stamp}");
    let rid = resource_id(&normalize_uri(&place).unwrap().0);
    let result = reads(&authors, stamp, &place, &rid).await;
    // Clean up what this test wrote, also when it failed: other tests read every Resource.
    get_neo4j_graph()?
        .run(
            Query::new(
                "namespaced_test_cleanup",
                "MATCH (u:User) WHERE u.id IN $authors
                 OPTIONAL MATCH (u)-[:AUTHORED_NAMESPACED]->(np:NamespacedPost)
                 DETACH DELETE np, u
                 WITH count(*) AS done
                 MATCH (r:Resource {id: $rid}) DETACH DELETE r",
            )
            .param("authors", authors.to_vec())
            .param("rid", rid.clone()),
        )
        .await?;
    result
}

async fn reads(authors: &[String; 2], stamp: i64, place: &str, rid: &str) -> Result<()> {
    let graph = get_neo4j_graph()?;
    let [first, second] = authors;
    for author in authors {
        graph
            .run(
                Query::new("namespaced_test_user", "CREATE (:User {id: $id})")
                    .param("id", author.clone()),
            )
            .await?;
    }
    let id = |n: i64| format!("{:013X}", stamp + n);
    write(first, &id(1), "paid", place, 1_000).await?;
    write(second, &id(2), "paid", place, 2_000).await?;
    write(first, &id(3), "condition", place, 3_000).await?;
    write(second, &id(4), "review", place, 4_000).await?;

    // The stream: newest first, filtered, never content.
    let base = format!(
        "/v1/stream/posts/namespaced?namespace=maps&parent={}",
        encode(place)
    );
    let body = get_request(&base).await?;
    assert_eq!(kinds(&body), ["review", "condition", "paid", "paid"]);
    assert!(!has_content(&body), "{body}");
    assert_eq!(
        body[0],
        json!({
            "id": id(4),
            "author": second,
            "namespace": "maps",
            "kind": "review",
            "uri": format!("pubky://{second}/pub/maps/v1/posts/{}", id(4)),
            "edit_id": id(4),
            "version_uri": format!("pubky://{second}/pub/maps/v1/posts/{}/{}.json", id(4), id(4)),
            "parent": place,
            "embed": null,
            "indexed_at": 4_000,
        })
    );
    let body = get_request(&format!("{base}&kind=paid")).await?;
    assert_eq!(body.as_array().unwrap().len(), 2);
    assert_eq!(body[0]["author"], json!(second));
    let body = get_request(&format!("{base}&kind=paid&author={first}")).await?;
    assert_eq!(body[0]["id"], json!(id(1)));
    assert_eq!(body.as_array().unwrap().len(), 1);
    let body = get_request(&format!("{base}&skip=1&limit=2")).await?;
    assert_eq!(kinds(&body), ["condition", "paid"]);
    let body = get_request(&format!("{base}&start=3000&end=2000")).await?;
    assert_eq!(kinds(&body), ["condition", "paid"]);
    let body = get_request(&format!("{base}&kind=found")).await?;
    assert_eq!(body, json!([]));
    let body = get_request(&format!(
        "/v1/stream/posts/namespaced?namespace=acme&parent={}",
        encode(place)
    ))
    .await?;
    assert_eq!(body, json!([]));

    // Counts per kind with the newest of each, by id and by URI.
    let counts = get_request(&format!(
        "/v1/resource/{rid}/namespaced/counts?namespace=maps"
    ))
    .await?;
    assert_eq!(
        counts["counts"],
        json!({"condition": 1, "paid": 2, "review": 1})
    );
    assert_eq!(counts["namespace"], json!("maps"));
    assert_eq!(counts["latest"]["paid"]["id"], json!(id(2)));
    assert!(!has_content(&counts), "{counts}");
    let by_uri = get_request(&format!(
        "/v1/resource/by-uri/namespaced/counts?namespace=maps&uri={}",
        encode(place)
    ))
    .await?;
    assert_eq!(by_uri, counts);
    let none = get_request(
        "/v1/resource/00000000000000000000000000000000/namespaced/counts?namespace=maps",
    )
    .await?;
    assert_eq!(none["counts"], json!({}));

    // The Resource reads that predate namespaced posts: a Resource only they name is absent.
    invalid_get_request(&format!("/v1/resource/{rid}/tags"), StatusCode::NOT_FOUND).await?;
    invalid_get_request(
        &format!("/v1/resource/by-uri?uri={}", encode(place)),
        StatusCode::NOT_FOUND,
    )
    .await?;
    invalid_get_request(
        &format!("/v1/resource/{rid}/replies"),
        StatusCode::NOT_FOUND,
    )
    .await?;
    // Once tagged (through the tag write the watcher uses) it reads as before, and counts no
    // namespaced reply.
    let (normalized, scheme) = normalize_uri(place).map_err(anyhow::Error::msg)?;
    graph
        .run(nexus_common::db::queries::put::create_resource_tag(
            first,
            rid,
            &normalized,
            &scheme,
            &format!("NSTEST{stamp}"),
            &format!("pubky://{first}/pub/social/v1/tags/NSTEST{stamp}"),
            "cafe",
            5_000,
        ))
        .await?;
    let view = get_request(&format!("/v1/resource/{rid}/tags")).await?;
    assert_eq!(view["resource"]["id"], json!(rid));
    assert_eq!(
        (&view["replies_count"], &view["embeds_count"]),
        (&json!(0), &json!(0))
    );
    assert_eq!(
        get_request(&format!("/v1/resource/{rid}/replies")).await?,
        json!([])
    );
    // The authors' own post streams hold none of them: empty, or no stream at all.
    let client = httpc_test::new_client(host_url().await)?;
    for author in authors {
        let res = client
            .do_get(&format!(
                "/v1/stream/posts?source=author&author_id={author}"
            ))
            .await?;
        match res.status().as_u16() {
            200 => assert_eq!(res.json_body()?, json!([])),
            404 => {}
            status => panic!("author stream answered {status}"),
        }
    }

    Ok(())
}

#[tokio_shared_rt::test(shared)]
async fn namespaced_reads_check_their_parameters_and_are_v1_only() -> Result<()> {
    TestServiceServer::get_test_server().await;
    let rid = "00000000000000000000000000000000";
    for path in [
        "/v1/stream/posts/namespaced".to_string(),
        "/v1/stream/posts/namespaced?namespace=social".to_string(),
        "/v1/stream/posts/namespaced?namespace=pubky.app".to_string(),
        "/v1/stream/posts/namespaced?namespace=Maps".to_string(),
        "/v1/stream/posts/namespaced?namespace=maps&kind=Paid".to_string(),
        "/v1/stream/posts/namespaced?namespace=maps&author=nope".to_string(),
        "/v1/stream/posts/namespaced?namespace=maps&limit=101".to_string(),
        format!("/v1/resource/{rid}/namespaced/counts"),
        "/v1/resource/not-hex/namespaced/counts?namespace=maps".to_string(),
        "/v1/resource/by-uri/namespaced/counts?namespace=maps".to_string(),
    ] {
        invalid_get_request(&path, StatusCode::BAD_REQUEST).await?;
    }
    for path in [
        "/v0/stream/posts/namespaced?namespace=maps".to_string(),
        format!("/v0/resource/{rid}/namespaced/counts?namespace=maps"),
    ] {
        invalid_get_request(&path, StatusCode::NOT_FOUND).await?;
    }
    Ok(())
}
