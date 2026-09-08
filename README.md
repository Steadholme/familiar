
## Frontend (v2, 2026-09-08)

The chat, prompts and flows surfaces follow the shared Steadholme v2 system
implemented from the Figma file `NFeGhCUYyXXzf6yBScyRo3` (Familiar, pink
accent). `/assets/familiar-20260908.css` is `crates/odyssey`'s canonical layer,
then this repo's `static/service.css`; the chat bundle is served at
`/assets/familiar-chat-20260908.js`. Bump both dates together in
`src/handlers/mod.rs` and in `src/handlers/chat.rs`'s tests when the assets
change.

`static/service.css` is generated in three parts: the domain token families
(chat surfaces, the violet tool family, the run status ramp), then the v2 kit
base with the pink accent, then this repo's own layer, then a short set of
overrides. Order matters — token definitions have to precede the layer that
reads them, and component overrides have to follow it.

Proposed actions carry the violet tool family, not the pink accent, so a draft
Familiar has written is never mistaken for something it already did. Familiar
still commits nothing: confirming only deep-links into the sibling app.

Vocabulary follows the estate rule that every visible string is a name, a value
or an action. The two footer slogans, the composer's gateway sentence and the
Flows intro paragraph are gone; the composer now states its keys, and Flows
opens with four counters.

`src/bin/familiar_fixture.rs` serves the app on 127.0.0.1:9135 from the
in-memory store with two synthetic conversations, a code block and a proposed
action. No Relay, no database, no egress.
