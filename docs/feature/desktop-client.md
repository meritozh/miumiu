# Native desktop client

Status: shipped

Chat and Work share a native desktop window. The daemon owns active turns and accepted work, so switching sessions or closing the window preserves their durable state.

Build with `cargo run --locked --features desktop --bin miumiu-desktop`, or
start the same window from `miumiu desktop` in a desktop-enabled build.
The Rust root mounts in the NSH native backend for the target OS. The
`desktop` feature selects the backend and UI dependencies.

The [desktop client](../../src/transport/desktop/) owns navigation, form state and
subscriptions to the daemon. Its connection actor submits versioned commands,
persists unresolved requests and publishes snapshots. The window can switch
between chat and work while a draft or a reviewed delivery stays bound to its
original session or version. Quitting joins the local connection actor. The
daemon owns the lifetime of accepted work.

Styled elements live in [miumiu-ui](../../crates/miumiu-ui/). Use the Rust
`nsh-base` element for its input, keyboard and accessibility behavior and
apply the product's styles in that crate. Consult Noop's implementation for
a missing or unsuitable element. The UI crate takes values and callbacks
from the desktop client. [NSH Rust guide](https://nsh.dev/docs/rust/) ·
[Noop controls](https://github.com/huacnlee/noop/tree/7b24e7e6d3c35be7455025c0c7d9c0a35619f9b4/app/ui)

The desktop inspector reads the selected run through the authenticated daemon.
Its context, memory, tools and model-route panels refresh independently.
Changing a session invalidates outstanding results belonging to the earlier
selection. The route displayed for a run describes that run. A newly selected
model applies to the next request.

## Reviewing work

The desktop preserves the draft and the exact work, question or delivery version under review. It records a pending mutation locally before sending it. Reopening looks up the original receipt; only an explicit retry resubmits the same request. Replacing the underlying store or rolling its cursor back quarantines unresolved operations. Read acknowledgements update the inbox independently of work execution.
