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

## Git-style command surface (26.4.16)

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

### Diagnostics

```bash
smk info                         # version, platform, and selected repository summary
smk doctor                       # installation + repository diagnostics
smk --repo ./data/project.smk doctor
smk doctor --deep                # verify every indexed CAS object with SHA-256
```

`doctor` checks the SMK runtime, repository layout, CAS index bounds, snapshot manifests, refs, transaction lock, and WAL journal. Deep verification reads and hashes every indexed object and may take time on large repositories. An initialized repository with no snapshots is a valid empty repository.

SMK supports both direct snapshots (`snap`) and staged commits (`add` + `commit`). The staging index stores immutable content-addressed file copies; the current staged-commit implementation assembles a temporary checkout before writing the next Merkle DAG snapshot. Reads from existing CAS objects retain the mmap-backed zero-copy path for uncompressed data. The staging-to-DAG path is being optimized to reuse unchanged subtrees without materializing the full base tree.

## License

MIT OR Apache-2.0

## Highlights (v26.4.16)

* **Merkle DAG & Inline Deltas:** Content-addressed trees with 4x16 MinHash PATCH deltas and fast subtree diffing.
* **True 3-Way DAG Merge:** Multi-parent ancestry graph (`parents.tsv`) with shortest-distance LCA resolution, delete/modify conflict detection, and standard conflict markers.
* **Crash-Safe WAL v4 & RepoLock:** Atomic `MoveFileExW` writes, directory `fsync`, full metadata rollback (`cas.idx`, `refs.tsv`, `parents.tsv`, `federation_state.tsv`), and PID-aware lock cleanup.
* **Parallel Sync & Federation:** Multi-worker SSH transfers (`smk pull --jobs`) and resilient multi-repo pools (`smk federate`).
* **Virtual FS & Analytics:** WebDAV range mount (`smk mount`), byte-range reads (`smk read`), cached O(1) stats, and built-in web UI.






## Benchmarks vs Git (Windows, local release binaries)

The following measurements compare Git and SMK on the same machine and local filesystem. Each result is a single run, not a statistically controlled benchmark; timings can vary with filesystem cache, background activity, and machine load.

### Results

| Workload | Operation | Git | **SMK** | SMK speedup |
| :--- | :--- | ---: | ---: | ---: |
| **64 MiB binary + 16-byte prefix insertion** | Initial commit / snapshot | 2,715.47 ms | **643.59 ms** | **4.22x** |
| | Incremental commit / snapshot | 2,692.94 ms | **366.93 ms** | **7.34x** |
| **2,000 files × 4 KiB (7.81 MiB); modify 100 files** | Initial commit / snapshot | 11,366.64 ms | **1,080.81 ms** | **10.52x** |
| | Incremental commit / snapshot | 817.67 ms | **315.49 ms** | **2.59x** |
| **256 MiB binary; overwrite 4 KiB at offset 128 MiB** | Initial commit / snapshot | 9,364.22 ms | **970.98 ms** | **9.64x** |
| | Incremental commit / snapshot | 9,235.49 ms | **1,171.36 ms** | **7.89x** |

### Repository storage

Sizes were measured after both versions were committed/snapshotted. “Total” includes the working file/tree as well as repository metadata and objects.

| Workload | Metric | Git | **SMK** |
| :--- | :--- | ---: | ---: |
| **64 MiB binary + prefix insertion** | Repository (.git / .smk) | 128.07 MiB | **64.10 MiB** |
| | Total including worktree | 192.07 MiB | **128.10 MiB** |
| **2,000-file tree** | Repository (.git / .smk) | 8.49 MiB | **8.63 MiB** |
| | Total including worktree | 16.30 MiB | **16.44 MiB** |
| **256 MiB binary + 4 KiB overwrite** | Repository (.git / .smk) | 512.18 MiB | **256.57 MiB** |
| | Total including worktree | 768.18 MiB | **512.57 MiB** |

### SMK snapshot accounting

- **64 MiB prefix insertion:** the second snapshot reported 0 new payload bytes, one inline PATCH of 24 bytes, and 67,108,856 deduplicated bytes.
- **2,000-file tree:** the second snapshot reported 10,815 new bytes, 100 PATCH records totaling 900 bytes, and 8,295,695 deduplicated bytes.
- **256 MiB file:** after the 4 KiB overwrite, the second snapshot reported 164,449 new bytes, no PATCH records, and 268,271,007 deduplicated bytes. This case demonstrates chunk-level deduplication, not an inline PATCH.

### Methodology and limitations

- The 64 MiB test inserted a 16-byte prefix into the binary.
- The tree test used 2,000 files of 4 KiB each and modified the first 100 files.
- The large-file test generated 256 MiB of random data and overwrote 4 KiB in the middle of the file.
- Initial and incremental operations were timed separately. Storage was measured after the second version.
- These are single-run local measurements. No warm-up series, repeated-run median, controlled cache state, peak-RAM measurement, or I/O instrumentation was collected.
- Incremental snapshot time for a large file includes scanning/processing the file; the 4 KiB modification size does not mean only 4 KiB was read.
- Results describe these workloads and this machine; they are not universal performance guarantees.



## Updating SMK

```bash
smk update                 # download and install the latest GitHub Release
smk update --check         # check for an update without installing it
smk update --cargo         # update from source with Cargo
```

Common command aliases are available; run `smk --help` to see the command list.
