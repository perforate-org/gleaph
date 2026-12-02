# Cross-tenant metadata access is a time-boxed, approved grant

Administrators used to read any graph's topology and schema through a standing bypass in `caller_may_access_graph`, the standing-privilege pattern privileged-access audits fail and a blocker for governance by approval chains. The bypass is removed: metadata of another tenant's graph is readable only through an unexpired `ReadMetadata` grant on that graph, or a `ControlPlane` grant, written by an elevation loop (`elevate_request` with a justification, `elevate_approve` by a second `MANAGE_AUTHORIZATION` holder) with a window from a fixed set (1 h, 4 h, 24 h, 7 d). The grant row itself, with requester, approver, justification and window, is the evidence.

## Considered Options
- Keep the bypass and log it: standing implicit elevation.
- An external PAM system issuing grants: the evidence would live outside the system.
- Session tokens separate from grant rows: a second mechanism to revoke, introspect and expire.

## Consequences
- Metadata grants never satisfy data-plane requirements, and data-plane grants never satisfy metadata ones.
- Self-approval exists only through the `EMERGENCY_ELEVATE` cap, and the row is flagged as emergency.
- Operators lose always-on cross-tenant visibility; recurring work needs recurring windows.
