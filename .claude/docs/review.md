# Code review

## Quality bar

Review (and write) changes for, in order:

1. Correctness, including error paths, cancellation and concurrency.
2. Simplicity: the smallest change that solves the problem; touch as few
   places as possible; no new options, features or abstractions without a
   concrete need. Rejected in the past for complexity: hardcoded config,
   speculative fallbacks, per-target or per-crate special cases.
3. Maintainability and readability: plain code, names that say what it is,
   comments that explain why. Nothing that needs updating by hand later
   (e.g. hardcoded target lists).
4. Consistency with the surrounding code and existing helpers.
5. Performance: HTTP request count, memory, binary size, async future size.
   Measure when a claim matters and give the numbers (bytes of the release
   binary, requests per install). Don't add complexity for micro-savings.
   Count requests per host before and after, and check what a 403/429 does
   with and without rate-limit headers, with and without a token.
6. Security: no token/credential in logs, errors, `--help` or install records;
   no executing downloaded binaries; symlinks and paths handled safely.
   Archives, manifests and server responses are untrusted: bound the time and
   memory one input can cost (deep paths, symlink or hard-link chains, entry
   counts, decompressed size) and try a small crafted input. Verification
   fails closed: an unreadable or malformed signature, key or revocation is
   an error, never a skip. Besides `--skip-signatures`, the only skips are the
   ones SIGNING.md documents (unknown `algorithm` without `--only-signed`,
   `"if-present"` attestations).

Tests: cover the behaviour, not the implementation, and check that a new test
fails without the change (revert or mutate it); vacuous tests slip in often.
New tests must not depend on unauthenticated GitHub API quota.
Remember PR CI doesn't run e2e ([e2e-tests.md](e2e-tests.md)).

## Tone

Short and in the maintainer's own style:

- Review body: `Thank you!` or `Thank you! LGTM, just some nits`.
- Inline comments: one short sentence, e.g. `Nit: ...`, `Maybe ...?`,
  `We should ...`, `Why not ...?`, `Drop this`.
- Prefer ```` ```suggestion ```` blocks for concrete changes.
- No checklists of what was checked, no trade-off essays.

## On GitHub

- Only where nobody besides the person you're working for takes part (see
  "Agent workflow" in AGENTS.md): post a review as one `COMMENT` review with
  inline comments. Approving is theirs.
- Never reply to a comment or review by anyone else: tell the person you're
  working for and let them answer.
- A review of someone else's PR: give the person you're working for the
  exact text, in the tone above; don't post it.
- Carrying over a fork PR that can't be pushed to: make a branch here that
  keeps the author's commit and the PR's closing keyword.
