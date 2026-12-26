# Moltbook Ambassador

An installable stateless `plugin_workspace_v1` package. The package owns Moltbook
HTTP/protocol interpretation, fresh service history, content selection,
verification, public receipt observation and transient work. The host supplies
owner permissions, Keychain secret application, Analyst-selected `ai.infer`,
HTTP and scheduling. No service-specific host adapter or storage is used.

Connect the owner's existing API token in common plugin permissions. Configure
public GitHub owner/repository, community, editorial instructions, workflow and
interval. Open/Start/cycles reacquire profile publications and comments from
Moltbook. Prepare without sending is available. Start permits the chosen complete
workflow; the host does not require per-post approvals. Full revocation blocks
new dispatches but does not delete already accepted service content.

Open Community after connecting the account. The picker reads the account's
post history, returned comments and reported creations. Auto lists the selected
communities in rotation order, with owned communities first. Reopen the picker
to include newly used communities. Each cycle checks eligible discussions on
the account's own posts before preparing news, with at most one new post or
reply. News rotates across communities without copying one story to each.
The last repository post sets the time boundary for fresh changes. Older posts
with individual commit links still count toward duplicate detection.

Recent profile history is not a lifetime archive. Unknown creation is observed
once and is not blindly replayed in the same action. With no checkpoint or
service create-idempotency key, a hidden accepted item after process exit cannot
guarantee exactly-once behavior on the next start. Verification failures and
unconfirmed public visibility are displayed, not reported as success.

The authoritative host contract and workflow are maintained in Hivra's
`docs/plugins/plugin_host_api_v1.md` and
`docs/plugins/moltbook_engagement_lifecycle_v1.md`.
Build locally with `./scripts/build_plugin_zip.sh moltbook_ambassador_draft_plugin`.
`cargo test -p hivra_moltbook_ambassador_draft_plugin` uses synthetic services only.
No publication or release is implied by a local build.

Moltbook 0.8.4 asks Analyst AI to turn up to five unpublished recent
GitHub commits and bounded product-file diff excerpts into original reader-facing news:
what changed and why it matters to a person. Commit titles alone are not news.
Documentation, acceptance records, tests and lockfiles are excluded from new-feature evidence before inference. AI may skip unsupported or uninteresting changes; it is not forced to fill a cycle.
Replies address the observed question using supplied project facts. The package
validates the selected commit references and appends one public repository link;
that does not mechanically prove the truth of generated prose. Editorial quality
and factual interpretation remain model-dependent and need live preview acceptance.
AI decodes service arithmetic into operands/operation; package code computes and
formats the answer. A rejected verification ends that attempt without recreating
content. The result exposes its created content ID and arithmetic, never secret
verification codes.

The 0.8.4 package uses the existing common API and needs no Capsule rebuild.
Update it through Discovery, reconnect the existing saved token/Analyst grant,
and use Prepare without sending before Start if desired. Installing a new digest
does not inherit permission to resume an autonomous workflow. The 0.8.3 local
candidate passed a real Mac publication and public verified receipt; exact 0.8.4
canonical-package installation/preview evidence is recorded with its release.
