# ratatui 0.30.2: the crossterm backend without default features

The published `ratatui` 0.30.2 depends on `ratatui-crossterm` with its default features, and
those turn on `crossterm_0_29`. `ratatui-crossterm` prefers 0.29 whenever both version features
are on, so an application that asks for `crossterm_0_28` still gets the 0.29 backend, and its
own crossterm 0.28 types (key events, `Event`) no longer match the backend's.

prime-agent stays on crossterm 0.28 because `vendor/crossterm` carries its input fixes (keyboard
probe timeout, reply watch, kitty dedup, Windows console fixes; see that crate's
`PRIME_AGENT_PATCH.md`). The one change here is `default-features = false` on the
`ratatui-crossterm` dependency in `Cargo.toml`; tests, benches and dev-dependencies were dropped
from the manifest because they are not shipped. Source is the crates.io 0.30.2 package unchanged.

Drop this vendored copy when either the vendored crossterm moves to 0.29 or ratatui publishes
the dependency without default features.
