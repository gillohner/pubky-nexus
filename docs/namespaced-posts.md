# Namespaced posts

Status: Draft. Experimental, on the `exp/maps-typed-posts` branch of this fork only.

A namespaced post is a post that an app writes under its own namespace, with kinds the app
defines, at `/pub/{namespace}/v1/posts/{postId}/{editId}.json`. The rules are in the specs
fork's `docs/namespaced-posts.md`; the first namespace is `maps` (Pubky Maps), whose kinds are
`paid`, `condition`, `found`, `access` and `review`.

Nexus indexes these posts only for the namespaces you list. It never stores or indexes their
`content`: clients read it from the author's homeserver.

## Turn it on

List the namespaces in the watcher settings (`[watcher]` in the `nexusd` config file):

```toml
extra_post_namespaces = ["maps"]
```

The default is an empty list: no namespace is indexed, and Nexus behaves as upstream. A
namespace is one path segment of `a-z`, `0-9`, `.`, `_` and `-`; `social` and `pubky.app`
are refused. Restart the watcher to apply a change. Nexus doesn't backfill: posts written
before you list a namespace are indexed only when they are written again.

## What is indexed

For a listed namespace, each PUT of a public post version is validated with the specs fork:
`maps` by its kind set and each kind's document, a namespace the specs don't know by the post
envelope rules only. A post that fails validation is dropped and not retried.

A valid post becomes a `NamespacedPost` node with:

- its address, `namespace`, `kind`, author, `parent` and `embed` addresses, and head version;
- an `AUTHORED_NAMESPACED` edge from the author;
- a `NAMESPACED_REPLY` edge to what `parent` names and a `NAMESPACED_EMBED` edge to what
  `embed` names. They resolve as a social post's references do: a social post is its `Post`
  node; a link of another scheme (`https`, `geo`, ...) or another app's `pubky://` object is
  the shared `Resource` node (the same id tags use for that link); a profile, file or tag
  parent is refused; anything else gets no edge.

Versions: each version file (`{editId}.json` or `{editId}-{label}.json`) is kept apart, and the
one with the greatest edit id is the head (for one edit id, the greatest file name), whatever
order the events arrive in. A DEL removes one version file; the post and its edges go with its
last one. A Resource that only that post named is deleted with it. A post the head names that
Nexus doesn't hold yet is a missing dependency, retried as for a social reply. When a DEL
uncovers an older version, or an edit keeps the references the post had, a post it names that
Nexus doesn't hold (deleted since, or not indexed yet) gets no edge; the edge isn't added when
that post arrives later.

The epoch rule is the one for `social/v1` writes: a namespaced post of a user Nexus reads
through `pubky.app` (or doesn't know) is ignored until the user's `social/v1` profile moves
them to `v1`.

## What is not indexed

- `content`, or anything derived from it: no property, no text search entry, no cache key.
- Nothing in Redis: no cache, no counts, no event line in `/v1/events`.
- No notification, mention, tag count or engagement score.

Namespaced posts appear in no read that existed before them: post streams, timelines, user
and post counts, threads, search, notifications, `replies_count`/`embeds_count` and a
Resource's replies. A Resource that only namespaced posts name reads as not found, as before.

A namespaced reply doesn't keep a social post or a user alive: a deleted post is deleted, not
tombstoned, and a user whose only relationships are namespaced posts is deleted with them (a
profile DEL or a moderator takedown of the profile); their posts come back only when written
again. A
Resource a namespaced post creates has no `indexed_at` until a tag or social post names it.

Limits of the experiment:

- A moderator tag on a namespaced post's address doesn't remove it.
- Emptying the list stops indexing but keeps what was indexed; the reads are served whatever
  the list says.
- A rejected post is logged with its namespace and kind only, never the reader's message,
  which can quote the document.

## Reads

All three are under `/v1` only and read the graph. None returns `content`: read it from the
homeserver at the post's `version_uri`.

Posts of a namespace, newest first by `indexed_at`. Filters: `kind`, `author`, `parent` (a
place link, normalised as for tags, or a social post address), `skip`, `limit` (1 to 100,
default 20), and `start`/`end` (newest and oldest `indexed_at`, Unix ms):

```sh
curl 'http://localhost:8080/v1/stream/posts/namespaced?namespace=maps&kind=paid&parent=https%3A%2F%2Fwww.openstreetmap.org%2Fnode%2F123456789'
```

```json
[
  {
    "id": "0034GTJ9NFM00",
    "author": "operrr8wsbpr3ue9d4qj41ge1kcc6r7fdiy6o3ugjrrhi4y77rdo",
    "namespace": "maps",
    "kind": "paid",
    "uri": "pubky://operrr8wsbpr3ue9d4qj41ge1kcc6r7fdiy6o3ugjrrhi4y77rdo/pub/maps/v1/posts/0034GTJ9NFM00",
    "edit_id": "0034GTJ9NFM00",
    "version_uri": "pubky://operrr8wsbpr3ue9d4qj41ge1kcc6r7fdiy6o3ugjrrhi4y77rdo/pub/maps/v1/posts/0034GTJ9NFM00/0034GTJ9NFM00.json",
    "parent": "https://www.openstreetmap.org/node/123456789",
    "embed": null,
    "indexed_at": 1796385600000
  }
]
```

Per kind, how many posts of a namespace reply to a Resource, with the newest of each kind
(`latest` holds the same objects as the stream):

```sh
curl 'http://localhost:8080/v1/resource/450a72e3da164bfc3ac5f4056f9e5c7c/namespaced/counts?namespace=maps'
```

The same for a link, normalised as for tags:

```sh
curl 'http://localhost:8080/v1/resource/by-uri/namespaced/counts?namespace=maps&uri=https%3A%2F%2Fwww.openstreetmap.org%2Fnode%2F123456789'
```

```json
{ "namespace": "maps", "counts": { "condition": 1, "paid": 3 }, "latest": { "condition": { "...": "..." }, "paid": { "...": "..." } } }
```

## Decisions

- 2026-12-04 **A `NamespacedPost` node with its own edge types, not a `Post`.** Many existing
  queries match `Post`, and some count `AUTHORED` and `REPLIED` edges with no label, so a
  filter in each would leak on the first one missed. Separate types keep them out by
  construction.
- 2026-12-04 **No Redis.** The reads come from the graph, so no content can reach a cache key
  and there is no cache to invalidate on an edit or DEL.
- 2026-12-04 **The head is the greatest edit id; a DEL removes one version.** Each version's
  kind and references, never its content, are kept on the node, so a DEL of the head falls back
  to the next version without a fetch.
- 2026-12-04 **The `social/v1` epoch rule.** A namespaced post is a `v1`-format write, so a
  user's namespaced posts and their `social/v1` comments are indexed from the same point.
- 2026-12-04 **A process-wide namespace list.** Event lines are parsed without the config in
  scope, so the watcher sets the list once at startup.
- 2026-12-04 **New `/v1` routes rather than filters on `/v1/stream/posts`.** That stream
  returns post views with content from the cache; namespaced posts have neither.
