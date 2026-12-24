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
| **Checkout / Stream RAM** | Scales with blob size | **O(1) payload memory + 44 B/chunk metadata index** |

## Quick Start

```bash
# Install from GitHub
cargo install --git https://github.com/288233197a-sudo/smk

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


## Download a Prebuilt Binary (No Rust/Cargo Required)

You do not need to install Rust or Cargo to use SMK. Download a ready-to-run binary for your operating system and CPU architecture from the [GitHub Releases](https://github.com/288233197a-sudo/smk/releases) page.

1. Open [SMK Releases](https://github.com/288233197a-sudo/smk/releases).
2. Select the latest release.
3. Download the asset that matches your OS and architecture.
4. Extract the archive if necessary, then run the `smk` executable (or add its directory to your `PATH`).

Use the Cargo installation below only if you prefer to build SMK from source.

## Git-style command surface (26.4.13)

SMK keeps its snapshot/CAS model while exposing familiar Git-style commands:

```bash
smk status                 # compare the current directory with HEAD
smk add README.md src/      # stage selected paths into the content-addressed index
smk status --short         # staged + unstaged porcelain-like status
smk reset README.md        # unstage a path (no args clears the index)
smk restore README.md      # restore working file from index, or HEAD
smk restore --staged README.md # reset staged content to HEAD
smk rm old-file.txt        # stage a deletion and remove the working file
smk commit -m "message"    # commit only staged content; unstaged edits remain
smk status --porcelain      # stable machine-readable status
smk log --oneline -n 10     # compact, limited history
smk diff v1 v2 --name-status # A/M/D file list between DAG snapshots
smk snap ./src -m "..."    # direct full-directory snapshot
smk switch feature         # switch branch
smk switch -c feature-x   # create and switch
smk show HEAD              # show epoch metadata
smk rev-parse HEAD         # resolve a ref to an SMK epoch
smk ls-tree HEAD -r        # list the Merkle tree
smk cat-file HEAD README.md # stream one virtual file
```

SMK supports both direct snapshots (`snap`) and staged commits (`add` + `commit`). The staging index stores immutable content-addressed file copies; the current staged-commit implementation assembles a temporary checkout before writing the next Merkle DAG snapshot. Reads from existing CAS objects retain the mmap-backed zero-copy path for uncompressed data. The staging-to-DAG path is being optimized to reuse unchanged subtrees without materializing the full base tree.

## License

MIT OR Apache-2.0

## Highlights (v26.4.13)

* **Merkle DAG & Inline Deltas:** Content-addressed trees with 4x16 MinHash PATCH deltas and fast subtree diffing.
* **True 3-Way DAG Merge:** Multi-parent ancestry graph (`parents.tsv`) with shortest-distance LCA resolution, delete/modify conflict detection, and standard conflict markers.
* **Crash-Safe WAL v4 & RepoLock:** Atomic `MoveFileExW` writes, directory `fsync`, full metadata rollback (`cas.idx`, `refs.tsv`, `parents.tsv`, `federation_state.tsv`), and PID-aware lock cleanup.
* **Parallel Sync & Federation:** Multi-worker SSH transfers (`smk pull --jobs`) and resilient multi-repo pools (`smk federate`).
* **Virtual FS & Analytics:** WebDAV range mount (`smk mount`), byte-range reads (`smk read`), cached O(1) stats, and built-in web UI.






## Real-World Benchmark vs Git (v26.4.13, Windows Release Build)

| Workload | Metric | Git | **smk** | Advantage |
| :--- | :--- | :--- | :--- | :--- |
| **50 MB Binary + 16 B Prefix Shift** | Repository Only (`.git` vs `.smk`) | 100.06 MB | **50.08 MB** | **2.0x smaller** |
| **50 MB Binary + 16 B Prefix Shift** | Total With Worktree (2 versions) | 150.06 MB | **100.08 MB** | **1.5x smaller** |
| **50 MB Binary + 16 B Prefix Shift** | Incremental Snapshot (`v2`) | 1,982 ms | **274 ms** | **7.2x faster** |
| **50 MB Binary + 16 B Prefix Shift** | Peak RAM (`v2`) | 8.91 MB | **8.18 MB** | **Lower RAM** |
| **2,000-File Tree (Merkle DAG)** | Repository Only (`.git` vs `.smk`) | 0.36 MB | **0.93 MB** | Per-chunk Deflate + DAG |
| **2,000-File Tree (Merkle DAG)** | Total With Worktree (2 versions) | 1.72 MB | **2.29 MB** | No loose objects |
| **2,000-File Tree (Merkle DAG)** | Initial Snapshot (`v1`) | 13,635 ms | **602 ms** | **22.6x faster** |
| **2,000-File Tree (Merkle DAG)** | Incremental Snapshot (`v2`) | 409 ms | **186 ms** | **2.2x faster** |
| **2,000-File Tree (Merkle DAG)** | Peak RAM (`v2`) | 8.34 MB | **8.96 MB** | ~Equal (~8.9 MB) |
| **2,000-File Tree (Merkle DAG)** | Tree Diff (`v1 -> v2`) | 370 ms | **46 ms** | **8.0x faster** |

