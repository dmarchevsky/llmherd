# clients-auth Specification

## Purpose

Who may use the proxy and as whom: the registered-tenant registry and its API keys, how identities are resolved and sanitised, blocking, and the `tenants.yaml` store.

## Requirements

### Requirement: Key rules and uniqueness

Tenant keys are either proxy-generated (`omq-…`) or any string the operator chooses (8–256 printable characters); keys and tenant names SHALL be unique across the registry, and malformed names or keys SHALL be rejected.

#### Scenario: Duplicate key refused

- **WHEN** an operator adds a key another tenant already owns
- **THEN** the addition is rejected

### Requirement: Reserved names cannot be claimed keyless

A keyless request whose `X-User-ID` matches a registered tenant name SHALL be queued apart as `unverified:<name>`, with none of that tenant's queue position, priority or stats. Keyless identity values SHALL be sanitised — clipped to 64 characters, control characters and whitespace runs collapsed, `:` stripped so the reserved namespace cannot be forged — while the original header still reaches the backend unchanged.

#### Scenario: Forged claim lands in its own lane

- **WHEN** `X-User-ID: alice` arrives without alice's key
- **THEN** it queues as `unverified:alice`

### Requirement: Blocking means disabling and dropping

Blocking a registered tenant SHALL disable it: its keys get `403` and its queued requests are dropped. A historical user-block on a name that is now a tenant SHALL be converted to disabled at startup; unregistered ids and IPs remain blocked as entries of their own.

#### Scenario: Blocked client's key gets 403

- **WHEN** a request presents the key of a blocked (disabled) tenant
- **THEN** the proxy answers `403`

### Requirement: An exact key match always beats the autopin pattern

The registry lookup SHALL first scan the stored keys; the autopin fallback SHALL run only when no stored key matches. An owned key SHALL never be reinterpreted by the pattern.

#### Scenario: Stored key wins

- **WHEN** a stored key happens to read like `<other-tenant>:<text>`
- **THEN** it resolves to its owning tenant, not to the prefix tenant

### Requirement: Bad autopin shapes resolve as unknown

Under autopin, a key whose prefix is not a registered tenant, whose label is empty, or that fails the key rules SHALL resolve as unknown, exactly as an unknown key does today.

#### Scenario: Unknown prefix

- **WHEN** autopin is on and a request presents `mallory:laptop` and no tenant `mallory` exists
- **THEN** the key resolves as unknown and the request falls back to keyless identity

### Requirement: Autopin defaults to off

`settings.label_autopin` SHALL default to off; with it off, key resolution SHALL behave exactly as before the feature.

#### Scenario: Off means unchanged

- **WHEN** autopin is off (default) and a request presents `alice:laptop` with no tenant owning that key
- **THEN** the key resolves as unknown and the request falls back to keyless identity

### Requirement: Tenant key identifies the queue owner

A request presenting a tenant API key (via `Authorization: Bearer` or `X-Api-Key`) SHALL queue under that tenant's name regardless of any `X-User-ID` it sends, and the key SHALL be removed before forwarding so it never reaches a backend. A disabled tenant still resolves — as disabled.

#### Scenario: The key wins over the header

- **WHEN** a request carries a valid tenant key and a different `X-User-ID`
- **THEN** it queues under the key's tenant, not the header value

### Requirement: tenants.yaml is the store and never silently resets

Tenant changes SHALL be saved immediately with an atomic replace to `settings.tenants_file`, written owner-only (`0600`); a hand-editable YAML form (a bare key string) SHALL load with generated ids, legacy JSON SHALL migrate, and a file that exists but cannot be parsed SHALL stop the proxy rather than be overwritten. When the tenants file is absent and the default `clients.yaml` sits beside it, the store SHALL rename that file once at startup and log it.

#### Scenario: Corrupt store stops startup

- **WHEN** `tenants.yaml` exists but fails to parse
- **THEN** startup fails instead of serving from an empty registry

#### Scenario: The old store file migrates

- **WHEN** `tenants.yaml` is absent and `clients.yaml` holds the registry
- **THEN** startup renames it to `tenants.yaml` and the tenants load unchanged

### Requirement: Renames and deletes move live state with the tenant

Renaming a registered tenant SHALL move its live state — queued requests, counters, fair-share position — to the new name, and deleting it SHALL return the name to an ordinary id.

#### Scenario: Rename keeps the queue

- **WHEN** a tenant with waiting requests and counters is renamed
- **THEN** the queue and counters continue under the new name without losing state

#### Scenario: Delete returns the name to the public

- **WHEN** a registered tenant is deleted
- **THEN** its name becomes an ordinary queue id with no saved state of the tenant

### Requirement: Label autopin enrols `<tenant>:<label>` keys

When `settings.label_autopin` is on, a presented key that no tenant owns SHALL be enrolled as a new key of the named tenant when it splits at its first `:` into a registered, enabled tenant's name and a non-empty label. The presented string becomes the key; the rest becomes the key's label. The enrolment SHALL be saved to `tenants.yaml` immediately.

#### Scenario: First use pins the label

- **WHEN** autopin is on and a request presents `alice:laptop` while no key owns that string and `alice` is an enabled tenant
- **THEN** the request queues as `alice`, and `tenants.yaml` now holds that key under alice with label `laptop`

### Requirement: A disabled tenant is never autopinned

A key naming a disabled tenant under autopin SHALL enrol nothing; it SHALL resolve as unknown, with none of that tenant's identity or privileges.

#### Scenario: Blocked tenant stays out

- **WHEN** autopin is on and a request presents `alice:phone` while alice is disabled
- **THEN** nothing is enrolled and the key resolves as unknown
