# Agent workflow tools

The agent owns the work identity, source shortlist, release/file/reference choice,
and any decision to download or play. These additive native tools do not replace
the existing independent search, inspection, execution or subtitle tools.

## Progressive search

Call `search_start` with the same `search`, `analysis` and optional `limits` as
`search`, plus optional `max_results` (1–200, default 20). It returns `job_id`
without waiting for all sources. Call `search_status` with that ID when another
snapshot is useful, or `search_cancel` when the agent has enough evidence.

Each source contributes after it finishes. `pending_sources`, `done`, `revision`,
`elapsed_ms`, source failures and `result.partial` disclose coverage. A running
snapshot can change order as more results arrive. Cancel preserves the results
of completed sources; it does not claim coverage of unfinished sources. All
results remain name claims. Strict `analysis.filters` run before the display
cap, using the same merge/analysis implementation as blocking `search`.

Jobs live only in the current MCP process. There are at most four active jobs,
eight retained finished jobs, a 16 MiB result retention limit per job, and a
300-second completion TTL. Resource-limit failure discloses incomplete results.
Disconnect cancels and drains all jobs. Expired/restarted IDs return an error;
they never silently repeat network work. Poll at useful intervals (for example
one second), rather than creating a tight loop of agent calls.

```json
{"search":{"query":"Mushoku Tensei S02","category":"anime","sources":["nyaasi","animetosho_community_006"]},"analysis":{"target":{"title":"Mushoku Tensei","season":2},"filters":{"release_sources":["bluray"]}},"max_results":10}
```

See the MCP tool schemas for exact inputs. No provider account or Python process
is needed by the progressive search coordinator itself.
