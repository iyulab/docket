Status: v0 implementation | 2027-01-02 | implemented

# ADR-0030: A server can be told to refuse writes, and counts what it refused

## Context

A queue that is being replaced, moved or archived has a period in which it must stay readable and must
not change. Until now the only ways to stop writes were to stop the server, which takes the reads with
it, or to ask every client to stop, which cannot be checked. Checking matters: once nothing new can be
filed, an unchanged item list no longer says whether anyone is still trying.

## Decision

1. **`DOCKET_READ_ONLY=<one line of text>` refuses every write.** The answer is `403` with that text as
   `error`, the field every client already shows, so the caller learns where to go instead. Unset, which is
   the default, nothing changes. Set but blank, or more than one line, the server does not start: an operator
   who set it meant to freeze the server, and a typo must not leave it writable. Same rule as `DOCKET_TOKEN`
   ([ADR-0026](ADR-0026-shared-token-auth.md)).
2. **A write is any API request that is not `GET`, `HEAD` or `OPTIONS`.** Decided by method, not by a list of
   routes: a write endpoint added later is refused without anyone remembering to list it.
3. **Refusals are counted** by UTC day, caller, operation and client, and read at `GET /refused-writes`. The
   caller is whoever the body names (`worker_id`, `author`, `requester`, or the `id` being registered);
   calls that carry no identity, such as tagging and archiving, count as `unknown`, and the `User-Agent` is kept
   to tell those apart. A request without a valid secret is a `401` and is not counted.
4. **The start of the period is stored**, and every day since is listed, so a day without attempts is an
   explicit zero. It survives a restart and ends when the server starts without the setting.
5. **`/status` reports `read_only`**, so the state can be checked without attempting a write.

## Consequences

- The server still writes to its own database file: the count, and the index maintenance every start does.
  Items, comments, tags, workers and aliases do not change.
- The counts live in that database, so a copy taken before the period starts does not contain them.
- Changing the setting takes a restart, like every other setting.
- `GET /refused-writes` is HTTP only. It is for the operator deciding whether the server can be turned off,
  not for a worker.

## Alternatives rejected

- **`503 Service Unavailable`.** It tells a client to try again later; nothing will be different later.
- **Opening the database read-only.** Starting up creates missing tables and rebuilds the search index, and a
  refused write would surface as a storage error instead of saying where to go.
- **Refusing in a proxy in front.** It can refuse, but it does not know who is calling: the identity is in the
  body.
- **An endpoint that switches it on.** Every holder of the shared secret could then freeze or thaw the server.
- **One log line per attempt.** A client retrying in a loop would grow it without bound, and the question is how
  many and who, not when each one came.
