# clients-auth Specification

## Purpose

Who may use the proxy and as whom: the registered-client registry and its API keys, how identities are resolved and sanitised, blocking, and the `clients.yaml` store.

## Requirements

### Requirement: Client key identifies the queue owner

A request presenting a client API key (via `Authorization: Bearer` or `X-Api-Key`) SHALL queue under that client's name regardless of any `X-User-ID` it sends, and the key SHALL be removed before forwarding so it never reaches a backend. A disabled client still resolves — as disabled.

#### Scenario: The key wins over the header

- **WHEN** a request carries a valid client key and a different `X-User-ID`
- **THEN** it queues under the key's client, not the header value

### Requirement: Key rules and uniqueness

Client keys are either proxy-generated (`omq-…`) or any string the operator chooses (8–256 printable characters); keys and client names SHALL be unique across the registry, and malformed names or keys SHALL be rejected.

#### Scenario: Duplicate key refused

- **WHEN** an operator adds a key another client already owns
- **THEN** the addition is rejected

### Requirement: Reserved names cannot be claimed keyless

A keyless request whose `X-User-ID` matches a registered client name SHALL be queued apart as `unverified:<name>`, with none of that client's queue position, priority or stats. Keyless identity values SHALL be sanitised — clipped to 64 characters, control characters and whitespace runs collapsed, `:` stripped so the reserved namespace cannot be forged — while the original header still reaches the backend unchanged.

#### Scenario: Forged claim lands in its own lane

- **WHEN** `X-User-ID: alice` arrives without alice's key
- **THEN** it queues as `unverified:alice`

### Requirement: Blocking means disabling and dropping

Blocking a registered client SHALL disable it: its keys get `403` and its queued requests are dropped. A historical user-block on a name that is now a client SHALL be converted to disabled at startup; unregistered ids and IPs remain blocked as entries of their own.

#### Scenario: Blocked client's key gets 403

- **WHEN** a request presents the key of a blocked (disabled) client
- **THEN** the proxy answers `403`

### Requirement: clients.yaml is the store and never silently resets

Client changes SHALL be saved immediately with an atomic replace to `settings.clients_file`, written owner-only (`0600`); a hand-editable YAML form (a bare key string) SHALL load with generated ids, legacy JSON SHALL migrate, and a file that exists but cannot be parsed SHALL stop the proxy rather than be overwritten.

#### Scenario: Corrupt store stops startup

- **WHEN** `clients.yaml` exists but fails to parse
- **THEN** startup fails instead of serving from an empty registry

### Requirement: Renames and deletes move live state with the client

Renaming a registered client SHALL move its live state — queued requests, counters, fair-share position — to the new name, and deleting it SHALL return the name to an ordinary id.

#### Scenario: Rename keeps the queue

- **WHEN** a client with waiting requests and counters is renamed
- **THEN** the queue and counters continue under the new name without losing state

#### Scenario: Delete returns the name to the public

- **WHEN** a registered client is deleted
- **THEN** its name becomes an ordinary queue id with no saved state of the client

### Requirement: Label autopin enrols `<client>:<label>` keys

When `settings.label_autopin` is on, a presented key that no client owns SHALL be enrolled as a new key of the named client when it splits at its first `:` into a registered, enabled client's name and a non-empty label. The presented string becomes the key; the rest becomes the key's label. The enrolment SHALL be saved to `clients.yaml` immediately.

#### Scenario: First use pins the label

- **WHEN** autopin is on and a request presents `alice:laptop` while no key owns that string and `alice` is an enabled client
- **THEN** the request queues as `alice`, and `clients.yaml` now holds that key under alice with label `laptop`

### Requirement: An exact key match always beats the autopin pattern

The registry lookup SHALL first scan the stored keys; the autopin fallback SHALL run only when no stored key matches. An owned key SHALL never be reinterpreted by the pattern.

#### Scenario: Stored key wins

- **WHEN** a stored key happens to read like `<other-client>:<text>`
- **THEN** it resolves to its owning client, not to the prefix client

### Requirement: Bad autopin shapes resolve as unknown

Under autopin, a key whose prefix is not a registered client, whose label is empty, or that fails the key rules SHALL resolve as unknown, exactly as an unknown key does today.

#### Scenario: Unknown prefix

- **WHEN** autopin is on and a request presents `mallory:laptop` and no client `mallory` exists
- **THEN** the key resolves as unknown and the request falls back to keyless identity

### Requirement: A disabled client is never autopinned

A key naming a disabled client under autopin SHALL enrol nothing; it SHALL resolve as unknown, with none of that client's identity or privileges.

#### Scenario: Blocked client stays out

- **WHEN** autopin is on and a request presents `alice:phone` while alice is disabled
- **THEN** nothing is enrolled and the key resolves as unknown

### Requirement: Autopin defaults to off

`settings.label_autopin` SHALL default to off; with it off, key resolution SHALL behave exactly as before the feature.

#### Scenario: Off means unchanged

- **WHEN** autopin is off (default) and a request presents `alice:laptop` with no client owning that key
- **THEN** the key resolves as unknown and the request falls back to keyless identity
