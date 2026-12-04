# Cloud download providers

The agent chooses the release, provider and output files. `download` executes
that decision and returns facts. It never searches or chooses another service.
No credentials are passed in tool arguments. Put keys in local
`debrid.json` under `services.<service>.api_key`; `TORRENTX_CONFIG_DIR` overrides
the default `~/.gemini/config`. Existing `realdebrid.json` remains compatible.

## Supported contracts

| Service | Add/read/link API | Selection in this adapter |
| --- | --- | --- |
| Real-Debrid | `torrents/addMagnet`, `torrents/info/{id}`, `torrents/selectFiles/{id}`, `unrestrict/link` | Cloud file selection and exact local outputs |
| AllDebrid | `v4/magnet/upload`, `v4.1/magnet/status`, `v4/magnet/files`, `v4/link/unlock` | Nested manifest, exact local outputs after cloud readiness |
| TorBox | `torrents/createtorrent`, `torrents/mylist`, `torrents/requestdl` | Whole cloud torrent; exact local output files. Completion uses `download_finished`, not the state label |
| Premiumize | `transfer/create`, `transfer/list`, `folder/list`, `item/details` | Resolve only the selected transfer's folder/file; nested exact local outputs |
| Debrid-Link | `seedbox/add`, `seedbox/list?ids=...` and returned file links | Exact transfer and selected local output files |
| Offcloud | `cloud`, `cloud/status`, `cloud/explore/{id}` | Detailed file manifest or legacy URL list; exact local outputs |
| EasyDebrid | `link/lookupdetails`, `link/generate` | Cached sources only; verify selected path/size again when links are generated |

All adapters perform bounded HTTPS JSON requests. They reject HTTP errors,
provider error envelopes, malformed/oversized responses, wrong identities and
non-HTTPS download links. No automatic retry of mutating add calls occurs.
No response body, credential or signed link is included in execution errors.
Returned signed links are used in memory to submit downloads, not saved in jobs.
An existing API's numerical ID is not portable to another provider.

## Requests and continuation

For inspecting existing cloud content without Torrentio, MCP `provider_files`
reads the chosen `service` / `transfer_id` and returns readiness plus exact file
IDs. TorBox can instead match `info_hash_v1` against its existing account library;
no match or duplicate transfers remain explicit. Other services require the ID.
`inspect_stream.provider_file` then resolves only the explicitly selected ready
file through the bounded HTTPS inspector. Neither call adds a magnet or changes
cloud selection. Real-Debrid unrestricts only the link corresponding to an
already selected file. Signed links remain private IPC, never execution records.

```json
{"schema_version":1,"operation":"download","reference":{"kind":"magnet","uri":"magnet:?xt=urn:btih:REPLACE_WITH_REAL_HASH"},"download":{"service":"torbox","client":"aria2"},"selection":{"paths":["Season/E01.mkv"]}}
```

Paths must match the provider's manifest exactly, not a guessed basename or an
episode number. `needs_selection` returns the manifest when multiple media
files exist. Never silently download a whole season instead of one file.
`selection.paths` controls local outputs; adapters reporting
`provider_download_scope:whole_torrent` may fetch the whole cloud torrent.
This capability is explicit and does not claim that the provider API itself
lacks other operations that this adapter does not use.

Use `execution_status` with the returned `job_id` to read cloud readiness.
It does not add, select, generate signed links or launch a local download.
Once ready, resume explicitly:

```json
{"schema_version":1,"operation":"download","reference":{"kind":"provider_transfer","service":"torbox","id":"RETURNED_TRANSFER_ID"},"download":{"client":"aria2"},"selection":{"paths":["Season/E01.mkv"]}}
```

`reference.service` identifies the owning provider. An explicit conflicting
`download.service` is rejected before any API request. Legacy transfer references
without a service retain Real-Debrid semantics. Job status records preserve the
service so that an ID never gets queried through another provider.

`waiting_provider` means preparation is pending; `provider_ready` means the
cloud has files, not that the user's local download finished. `submitted`
confirms only the downloader's acknowledgement. Local completion monitoring is
not supplied by these adapters.

EasyDebrid's published API documents cached lookup/generation, not asynchronous
transfers. For it `transfer_id` is a local SHA256 source identity, with the
caller-selected magnet stored under `torrentx-provider-transfers/easydebrid`.
No key or signed URL is stored there. `cache_miss` and
`capabilities.asynchronous_transfer:false` are returned when it is not cached.
Status only repeats the read-only cache lookup; it never invents progress.

## Sources and verification boundary

Reviewed official documentation:

- [Real-Debrid](https://api.real-debrid.com/)
- [AllDebrid](https://docs.alldebrid.com/)
- [TorBox](https://api-docs.torbox.app/) and its [OpenAPI](https://api.torbox.app/openapi.json)
- [Premiumize](https://www.premiumize.me/api)
- [Debrid-Link](https://debrid-link.com/api_doc/v2) and its public machine-readable documentation at `/api/v2/api_doc/infos`
- [Offcloud](https://github.com/Offcloud/offcloud-api)
- [EasyDebrid](https://easydebrid.com/apidoc/index.html)

For Offcloud's newer detailed manifest, the [StremThru implementation](https://github.com/MunifTanjim/stremthru/blob/main/store/offcloud/cloud.go)
was inspected as compatibility evidence; no third-party code was executed or copied.

`python -m unittest discover -s tests -p test_debrid_providers.py` verifies
provider responses, lifecycle, exact selection, identity binding, credential
handling, pending/cache-miss cases and read-only status offline. Existing
Real-Debrid regressions remain in `test_execution.py`. Paid-account end-to-end
availability, quota and subscription behavior require a real user account;
passing fixture tests does not establish those live properties.

### TorBox downloads

The local aria2 adapter caps connections at four when a selected link comes
from a known TorBox transfer or TorBox Torrentio result. The SSH worker
already uses one connection. Direct HTTPS transfers to local aria2 save the
selected response as a file rather than following torrent or Metalink data.

### Checking TorBox cache for search results

Search the relevant sources first, then pass the matching result indices and
references to `torbox_cache`. It extracts the v1 hash from the reference and
checks up to 80 candidates in one batch via TorBox `checkcached`. Results
identify each candidate by its search index and give the reported byte size
when available. A failed request gives `unknown`; a reference without a
known v1 hash gives `not_checkable`.

`search` and `search_start` prefer cached candidates within the same eligibility
group when TorBox is configured. Set `cache:{"service":"torbox","mode":"only"}`
to return confirmed hits only, or use mode `off` to skip cache checks. Strict
release filters run first. The first 80 matching candidates are considered for
the cache check before the result display limit. Progressive search completes
the check once; in `only` mode its interim results stay empty until checked.

`provider_library` is for existing transfers in the user's account.
`torbox_cache` opens no transfer, resolves no download link and leaves the
release and any later execution to the agent.
