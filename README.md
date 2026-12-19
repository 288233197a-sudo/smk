# smk

**Zero-copy streaming content-addressable version control without working trees.**

Built in Rust for AI models, large datasets, and Unix pipe-first workflows where traditional Git duplicates storage or requires full disk checkouts.

## Why smk?

* **No Working Tree Required (`O(1)` RAM):** Stream any epoch directly to `stdout` (`smk stream | ...`) or materialize files/directories on demand (`smk checkout`).
* **Content-Defined Chunking (FastCDC):** Rolling 64-bit Gear Hash splits streams into 16 KB – 256 KB blocks. Inserting bytes at the beginning of a file does not break deduplication for the rest of the stream.
* **Inline Binary Deltas (`PATCH`):** Similar base chunks are matched via content-dependent 64-bit sketches and stored as compact inline patches inside `.smask` with zero new bytes written to `cas.pack`.
* **Zero-Copy `mmap` Assembly:** Reconstructs streams directly from memory-mapped `cas.pack` segments with end-to-end `SHA-256` and `BLAKE3` integrity verification.
* **Zero-CAS Diff & Rebase:** Compare epochs or rebase epoch ancestry instantly by inspecting `.smask` metadata without touching payload blocks.
* **Built-in Lightweight Web UI & SSH Sync:** Includes a zero-dependency local web interface (`smk web`) and daemonless `push` / `pull` over standard SSH.

## Architecture

```text
stdin / file / dir ──► FastCDC (Gear Hash) ──► SHA-256 Deduplication ──► cas.pack (append-only)
                                                       │
                                                       ▼
O(1) payload RAM stdout ◄── Zero-Copy mmap + PATCH ◄── vN.smask (BLAKE3-sealed)
```

## Benchmark Example (5.24 MB Binary + 5-Byte Prefix Insertion)

| Metric | Git | smk |
| :--- | :--- | :--- |
| **New CAS storage written** | ~5.24 MB (full blob copy) | **0 bytes** (`13 B` inline `PATCH`) |
| **Metadata / Manifest size** | Pack index overhead | **3.19 KB** (`.smask`) |
| **Checkout / Stream RAM** | Scales with blob size | **O(1) payload memory (44 B/chunk metadata index)** |

## Quick Start

```bash
# Install from source
cargo install --path .

# Initialize a CAS repository
smk init

# Snapshot a directory, file, or stdin stream
smk snap ./src -m "initial snapshot"
cat weights.safetensors | smk snap -m "base weights"

# Branching, tagging, and history
smk branch exp-quant -s
smk snap ./weights_int8.bin -m "int8 quantization"
smk tag v1.0-prod
smk log

# Instant metadata-only diff (Zero-CAS read)
smk diff main exp-quant

# Stream directly into another process or materialize to disk
smk stream v1.0-prod > restored.bin
smk checkout main ./restored_src

# Start built-in web UI (uses ~4 MB RAM)
smk web --port 8090

# Sync missing chunks over SSH
smk push user@server:/srv/project.smk HEAD
```

## License

MIT OR Apache-2.0


## v0.3.0 Architecture & Features

* **Merkle DAG:** Directories are stored as SHA-256 content-addressed trees (`TreeNode` -> `FileNode` -> `ChunkList`) for `O(log N)` subtree diffing.
* **8-Band MinHash Sketch-Indexed Adaptive PATCH:** 8-band MinHash similarity sketch indexing finds similar base chunks in `O(1)` time and weighs delta size against reconstruction CPU cost.
* **Crash-Safe WAL & Repo Locking:** Write-Ahead Logging with `fsync` + atomic `rename` metadata updates, exclusive `repo.lock`, and automatic tail truncation on dirty startup.
* **Parallel & Resumable Sync:** Multi-worker `smk pull --jobs N` with per-chunk `SHA-256` verification and immediate index persistence.
* **Virtual Filesystem (`smk read` & `smk mount`):** Read arbitrary byte ranges (`--offset` / `--len`) or mount any revision as a local WebDAV/HTTP-Range drive.
* **Storage Analytics, Timeline & Artifact Registry (`smk stats` / `smk web`):** Inspect deduplication ratios, visual epoch timelines, and download tagged artifacts via `/artifacts/<tag>`.

## v0.3.0 Engine Capabilities

* **Merkle DAG with Inline Binary Deltas:** Directories are stored as SHA-256 content-addressed trees (`TreeNode` -> `FileNode` -> `ChunkList`) with 4-band LSH-indexed `PATCH` deltas inside `FileNode` and `O(log N)` subtree diffing.
* **Adaptive Cost-Aware PATCH:** Evaluates delta size, reconstruction operation count, and net byte savings before emitting inline patches.
* **Crash-Safe WAL & Exclusive Repo Locking:** Write-Ahead Logging with `fsync` + atomic `rename` metadata updates, exclusive `repo.lock`, and automatic tail truncation on dirty startup.
* **Parallel & Resumable Sync:** Multi-worker `smk pull --jobs N` with per-chunk `SHA-256` verification and atomic batched index persistence.
* **Virtual Filesystem (`smk read` & `smk mount`):** Read arbitrary byte ranges (`--offset` / `--len`) or mount any revision as a multi-threaded local WebDAV/HTTP-Range drive.
* **Storage Analytics, Timeline & Artifact Registry (`smk stats` / `smk web`):** Cached `O(1)` deduplication analytics, interactive epoch timelines, and direct artifact downloads via `/artifacts/<tag>`.



## v26.4.2 Highlights

* **SMK Object Federation (`smk federate`):** Connect multiple independent CAS repositories (`federate add / list / sync --verify`) into a unified object pool with transparent chunk fallback and end-to-end `SHA-256` verification.
* **PID-Reuse Safe `RepoLock` & Atomic `MoveFileExW`:** Verifies process identity and timestamps in `repo.lock` alongside zero-gap atomic file replacement on Windows and Unix.
* **Strict WebDAV Range Compliance:** Returns proper `HTTP 416 Range Not Satisfiable` responses for out-of-bounds or inverted byte ranges.
