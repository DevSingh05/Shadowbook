## What and why

<!-- What changes for a bot or a user, and why. One or two sentences is fine. -->

Closes #

## Matches mainnet: evidence

<!--
For any change to what a client sees (a reply, an error string, a fill, a fee, margin):
the public /info read, mainnet fill, docs page or SDK source that shows mainnet does this,
with the UTC date. Never sign against mainnet to get it. Delete this section if it does not apply.
-->

## Checklist

- [ ] `tools/check.sh` passes (fmt, clippy with `-D warnings`, tests)
- [ ] A test that fails without this change (name it: )
- [ ] `docs/spec` (or the guide it affects) updated
- [ ] A line in `CHANGELOG.md` under `## Unreleased`
- [ ] Dashboard changes: `node test/frames.mjs` passes in `tools/json-render-tui`
