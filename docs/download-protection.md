# Download protection on Windows

TorrentX checks files downloaded through the native `torrent_file` route (one explicitly selected file). The downloader writes to a temporary file in the destination directory. After verifying the selected torrent and byte count, it locks the staged file, compares its SHA-256 with the digest of the received bytes, and asks the installed Microsoft Defender engine to scan it. The read handle denies other opens for writes or deletion until publication of the same file identity at the destination. Publication requires a filesystem that supports hard links and does not overwrite an existing file.

| Route | TorrentX protection |
| --- | --- |
| Native exact-file P2P download | Scan and deny publication on detection, uncertainty, executable signatures or recognized archives |
| Local HTTPS and Debrid links downloaded by aria2 | The worker uses a temporary staging directory and scans before publishing. Use `execution_status` for `download_progress.download_protection` and completion evidence |
| Local HTTPS and Debrid links handed to IDM or FDM | Submission only for protection purposes. `download_protection.verdict=not_scanned` on the direct download receipt |
| Whole torrent handed to qBittorrent | The client writes the files. The direct download receipt reports `not_scanned` |
| Remote SSH download | The remote Windows worker scans the staged media and any supplied subtitle before publishing them, whichever downloader it uses. Read per-file evidence under `submissions` and `subtitle` |
| Provider library, direct playback and TV handoff | No staged local file for this gate |
| Subtitle provider downloads and archives | On Windows the selected subtitle is validated as text and scanned before publication. ZIP selection supports unencrypted Stored and Deflate members with safe paths. Only the selected subtitle is decompressed, with an 8 MiB limit. A host without a supported scanner holds archive members |

Use `execution_status` with the same job ID across `scanning_download`. A completed protected job has `download_protection` with the engine, verdict, file class, publication decision, duration, and `published_identity_verified`. Use its `target_path` for subsequent operations. `download_blocked` and `download_held` are terminal failures with no usable path in the receipt. Explain the verdict and policy to the user, and avoid falling through to another downloader to retry the same blocked file.

The local aria2 worker disables config-file hooks. Whole magnets use the separately selected P2P route or a desktop client. Protected aria2 downloads require a destination filesystem that supports hard links.

`no_threat_reported` means Defender explicitly reported that result for the staged path. Unknown, localized or ambiguous scanner output is inconclusive. A recognizable archive is held by the general download routes. The subtitle route handles ZIP separately and passes the selected validated text member through the same gate on Windows. Executables and scripts identified by the filename or signature are blocked even when Defender reports no threat. The temporary file is cleaned up on normal job exit. Existing originals remain in place and the worker does not provide a permanent quarantine.

The scan runs in custom scan mode with remediation disabled for that invocation. TorrentX controls publication. Windows Defender settings and real-time protection are independent. The receipt attests to file identity at publication and does not attest to later modifications or guarantee that the file is safe. [Microsoft Defender command-line reference](https://learn.microsoft.com/en-us/defender-endpoint/command-line-arguments-microsoft-defender-antivirus)
