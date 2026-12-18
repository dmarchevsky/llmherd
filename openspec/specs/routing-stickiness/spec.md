# routing-stickiness Specification

## Purpose

Which engine serves a conversation: model-aware eligibility, load-aware selection, sticky session keys and TTLs — and, on lease-mode engines, a hard engine pin with offline failover.

## Where it lives

`src/dispatcher.rs` (affinity map, `pick_sticky_backend`, `record_affinity`, session keys), engine pins in `src/scheduler/`.

## Requirements

### Requirement: Model-aware eligibility and bounded name matching

A request SHALL be eligible only for backends that list its model. Name matching SHALL be deterministic and bounded: exact, `:latest`/case-insensitive, or publisher-/quant-suffixed variants of the same id (`qwen3-27b` reaches `unsloth/qwen3-27b@q8_0`); arbitrary substrings SHALL never match (an unrelated `...-abliterated` build is not the model).

#### Scenario: Publisher prefix does not hide a model

- **WHEN** a client requests a bare model name and a backend lists it under a publisher prefix
- **THEN** the backend is eligible

#### Scenario: Lookalike substring refused

- **WHEN** the only candidate differs from the requested name by an unrelated suffix
- **THEN** it is not treated as a match

### Requirement: Load-aware selection among eligible backends

Among eligible backends the proxy SHALL prefer ones where the model is already loaded and ready (Ollama `/api/ps`, LM Studio loaded instances; non-reporting backends count as ready when they list the model), then cold backends with nothing loaded, and only as a last resort one that would have to evict a different loaded model.

#### Scenario: Warm GPU wins

- **WHEN** one eligible backend has the model in memory and another would have to evict to load it
- **THEN** the loaded backend is chosen

### Requirement: Sticky session keys

With `settings.sticky_routing` (`off` | `header` | `prompt` (default) | `identity`) the proxy SHALL key a conversation by the `X-Session-Id` header or `prompt_cache_key` (`header`), plus a fingerprint of the first turn (`prompt`), plus the tenant id (`identity`). The fingerprint SHALL ignore whitespace, field order and a leading `system` turn, hash at most the first 16 KiB, treat a different model as a different conversation, and be computed only for completion routes.

#### Scenario: Untouched client gets affinity for free

- **WHEN** a chat client resends the whole history each turn with no session headers
- **THEN** `prompt` mode recognizes the conversation by its first turn and prefers its backend

#### Scenario: Formatting does not re-key

- **WHEN** the same first turn arrives reformatted or with an added leading system turn
- **THEN** the fingerprint is unchanged

### Requirement: Sticky is a preference, never a pin

Under fair mode, if the remembered backend is offline, no longer serves the model, or runs more than `settings.sticky_lag` more requests than the emptiest eligible backend, the request SHALL go through normal load-balancing and the conversation SHALL follow. Remembered conversations SHALL expire after `settings.sticky_ttl`, be capped by `settings.sticky_max_entries`, and be forgotten when the backend list changes. Lease-mode engines pin instead (see the engine pin requirement here).

#### Scenario: Busy sticky backend loses the conversation

- **WHEN** the preferred backend exceeds the lag threshold against the emptiest eligible one
- **THEN** the request is load-balanced normally and the affinity moves with it

### Requirement: Decision-model isolation

`POST /v1/systemone` SHALL be routed only to System One backends (detected or pinned via `kind: systemone`), and such backends SHALL never receive `/api/*` or OpenAI chat routes; a route their family cannot serve SHALL be refused, not misrouted. The body SHALL pass through byte-for-byte.

#### Scenario: Families are not interchangeable

- **WHEN** an Ollama request could reach a detected System One backend that lists the model
- **THEN** that backend is not eligible for the route

### Requirement: Session tags and labels

Every identifiable conversation SHALL carry a six-hex session tag. `X-Session-Name` SHALL be display text only — lowercased, kept to 64 characters of letters, digits, `-` and `.`, control characters stripped — and SHALL never enter the session key.

#### Scenario: Rename cannot drop affinity

- **WHEN** a session's label changes mid-conversation
- **THEN** its sticky routing key is unchanged

### Requirement: Concurrent backend health probing

The proxy SHALL probe all backends concurrently every 10 seconds, each probe bounded by its own 5-second timeout, covering API-type detection and the model listing; endpoints a backend rejects SHALL be remembered and skipped until re-checked, and offline backends SHALL be skipped and marked.

#### Scenario: One dead backend does not stall status

- **WHEN** one backend is unresponsive while others answer
- **THEN** the others' probes complete on their own timeouts and their state stays current

### Requirement: Lease-mode sessions pin to their engine

On lease-mode backends affinity SHALL become a hard engine pin: while a session holds a lease or warm residency on an engine, its turns SHALL go to that engine even when another eligible engine idles. When the pinned engine goes offline (health probe failing), the engine pin SHALL be released and the session's next turn SHALL route by normal eligibility, pay one cold prefill, and pin to its new engine. When the old engine returns, sessions SHALL not move back.

#### Scenario: Pin ignores an emptier engine

- **WHEN** a leased session's engine is fully busy and a second eligible engine idles
- **THEN** the session's next turn still queues behind its own engine's work

#### Scenario: Offline engine releases the engine pin

- **WHEN** the pinned engine stops answering its health probe and the session sends its next turn
- **THEN** the turn routes by normal eligibility to another engine, runs cold, and the session pins there

#### Scenario: No alternative engine

- **WHEN** the pinned engine goes offline and no other online engine serves the model
- **THEN** the request fails by the existing fail-fast rules (503 after `stuck_timeout`) rather than queueing on the dead engine

#### Scenario: Engine return causes no move

- **WHEN** the old engine answers health probes again
- **THEN** sessions that migrated stay on their new engine until normal warm-residency expiry
