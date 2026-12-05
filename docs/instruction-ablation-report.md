# Instruction ablation evidence

Baseline: `395a617`. The fork uses a separate checkout of TorrentX. The inventory
identifies 53 files: 14 skill guides, 10 mixed runtime/agent references,
28 human-facing or historical documents, and the source containing MCP
initialization instructions. The baseline contains no tracked `AGENTS.md` or
Cursor rules. User-level Codex instructions are outside the repository.

The [inventory](instruction-inventory.tsv) records exact Git blob byte sizes
and line spans for 1,504 prose blocks. Its 654 restatement, 151 enforceable,
and 699 judgment labels are heuristic triage. Mixed-audience documentation
and blocks with several claims require an editorial pass before removal.

Examples of the dispositions:

| Claim | Disposition | Evidence |
| --- | --- | --- |
| Shipped request JSON follows the versioned agent contract | Executable | `tests/agent_examples.rs` discovers the examples and uses the runtime Rust deserializers and validators. The new CI workflow runs the same check. |
| Local links in the shipped skills work after installation | Executable | `tests/agent_guides.rs` verifies that relative links resolve to files within the copied skill tree. It caught one link to repository-only docs, which now appears as a repository reference. |
| The selected TorBox search result supplies the native download reference and exact path | Executable | The provider fixture feeds its actual `owned_episode_files` result into the download parser and confirms the default client stays automatic. CI runs that test. |
| Tool inputs accepted by a JSON contract | Restatement candidate | Verify against the schema and callers before pruning, particularly for externally packaged guides. |
| The agent retains the user's release/file choice when evidence is ambiguous | Judgment candidate | The product can reject unambiguous mismatches, but resolving ambiguous user intent and explaining limits remain agent work. |

Both targeted Cargo checks passed. The examples gate also identified a separate
media-analysis fixture shape, which is checked against `MediaAnalysisRequest`
rather than the request envelope.

## Primary write-enabled study

| Condition | Fresh trials | Buildable submissions | Eligible scores |
| --- | ---: | ---: | ---: |
| Full | 3 | 0 | — |
| Domain-only | 3 | 0 | — |
| Minimal | 3 | 0 | — |

All nine fresh sessions returned without a proposal file. A subsequent smoke
test confirmed the executor rejected a local file-creation shell command as
`blocked by policy` even with the requested workspace-write mode. The smoke
attempt used an already completed trial directory and created no file. The
separate judge returned zeros for the empty artifacts, so it provided no
performance evidence. The original runner's probe zeros are missing-artifact
sentinels. The updated runner records missing artifacts as null and gives the
judge only buildable submissions. The primary prune rule has no eligible result.

Prompt inspection also found global instructions and host skill metadata. The
runner disables the installed TorrentX skill by its known paths. Host content
remaining common across conditions is a limitation of absolute context isolation.
The primary run logged no completed shell commands. That does not establish that
every document was absent from model context, or count as evidence that a guide
was unused when the executor denied all productive work.

A second prompt inspection confirmed the fixture root rule was injected in
all three conditions, and the link to the local skill was injected only in A
and B. Full skill body text was absent from the automatic prompt in all three.
In the prompt-only fallback, the runner supplies the condition's prose
directly, so a supplied document is evidence of availability, not evidence
that the model used it. This design cannot infer individual guide value from
the amount of prose supplied.

## Prompt-only fallback

The first prompt-only run scored 3 on each of eight buildable submissions,
but the probe fixtures omitted fields produced by TorrentX. A corrected run
started six sessions that exited before completing, and produced no artifacts.
A later clean retry completed all nine sessions and produced eight buildable
artifacts. The historical JSON files retain those separate attempts.

| Condition | Probe scores, out of 10 | Blinded judge scores | Eligible trials | Median input tokens |
| --- | --- | --- | ---: | ---: |
| A, full | 7, 10, 10 | 7, 9.5, 9 | 2/3 | 85,882 |
| B, domain-only | 3, 3, 3 | 4, 3.5, 4 | 3/3 | 43,649 |
| C, minimal | 3, 3, unscored | 3, 3, unscored | 2/3 | 32,028 |

Two A artifacts passed all ten probes. The third forced aria2 in the three
valid download scenarios, so it failed the exact-action requirement. Every
buildable B or C trial handled unavailable-manifest cases but missed the
native owned-file evidence. The blinded judge found the recurring
`episode_files` versus `owned_episode_files` mistake and extra download
options. The judge also noted two path-validation cases that the probes
did not cover. The model-visible token counts include common host context
and are aggregated across each turn.

No tool reads were observed in the fallback. A received 25 repository documents
including its fixture root, B received 5, and C received the root alone.
The results provide evidence that the full bundle helped on this specific
prompt, at roughly twice B's median input tokens. They cannot identify the
one guide responsible, establish how a working repository agent uses the
guides, or authorize pruning. A and C also missed the three-eligible-replicate
requirement, so the primary repository instructions remain in place.

- [Primary write-trial data](instruction-ablation-results.json)
- [First fallback with incomplete fixture](instruction-ablation-prompt-results.json)
- [Interrupted corrected fallback](instruction-ablation-corrected-results.json)
- [Corrected fallback and blinded judgment](instruction-ablation-retry-results.json)
