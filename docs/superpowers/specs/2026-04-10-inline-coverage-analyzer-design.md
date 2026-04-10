# Inline Coverage Analyzer for mega-evm

**Date:** 2026-04-10
**Branch:** liquan/mega_evm_coverage
**Status:** Draft

## Problem

The current coverage analysis workflow requires three separate stages:

1. **Rust validator** generates per-block `.profraw` files
2. **Python `coverage_analyzer`** calls `llvm-profdata`/`llvm-cov` to extract coverage data
3. **Python `setcover`** computes the minimal set of blocks contributing new coverage

This manual/scripted pipeline is fragile and requires switching between Rust and Python. The goal is to integrate stages 2 and 3 into the Rust validator so it can continuously analyze coverage inline as blocks are validated.

## Scope

- Only the **mega-evm** crate's coverage is tracked (filter via `--ignore-filename-regex`)
- Single-worker coverage mode (already enforced by `--coverage`)
- LLVM tools (`llvm-profdata`, `llvm-cov`) are invoked via `std::process::Command` (not reimplemented)
- Existing `CoverageState` and profraw generation remain unchanged

## Design

### Architecture

```
validate_one()
  ├── validate_block() → profraw (existing)
  └── CoverageAnalyzer::analyze_block() (NEW)
        ├── profraw → tmp profdata         (llvm-profdata merge -sparse)
        ├── tmp profdata → coverage JSON   (llvm-cov export)
        ├── parse JSON → covered_set       (Rust: serde_json)
        ├── diff against global_covered_set
        │     ├── new lines found:
        │     │     ├── merge into merged.profdata (llvm-profdata merge)
        │     │     ├── update global_covered_set
        │     │     ├── record ContributingBlock
        │     │     └── update persistent files
        │     └── no new lines:
        │           ├── delete profraw + tmp profdata
        │           └── log "no new coverage"
        └── log coverage status
```

### Data Structures

#### `CoverageAnalyzer` (new struct in `coverage.rs`)

```rust
pub struct CoverageAnalyzer {
    /// Path to llvm-profdata binary
    llvm_profdata: String,
    /// Path to llvm-cov binary
    llvm_cov: String,
    /// Path to the instrumented validator binary
    binary_path: String,
    /// Directory for merged results output
    results_dir: PathBuf,
    /// Path to the merged profdata file
    merged_profdata_path: PathBuf,
    /// Global set of all covered (filename, line) pairs seen so far
    global_covered_set: HashSet<(String, u32)>,
    /// Total number of instrumented lines in mega-evm (set on first analysis)
    total_instrumented_lines: usize,
    /// Ordered list of blocks that contributed new coverage
    contributing_blocks: Vec<ContributingBlock>,
    /// Total blocks analyzed (including those with no new coverage)
    total_blocks_analyzed: u64,
}
```

#### `ContributingBlock`

```rust
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContributingBlock {
    pub block_number: u64,
    pub block_hash: String,
    pub new_lines_count: usize,
    pub cumulative_covered: usize,
    pub cumulative_coverage_pct: f64,
    pub new_lines_detail: Vec<(String, u32)>,  // (filename, line_number)
}
```

### LLVM Tool Discovery

Implemented in Rust, matching the logic from Python `config.py`:

1. Check CLI args `--llvm-profdata` / `--llvm-cov`
2. Run `rustc --print sysroot`, search `<sysroot>/lib/rustlib/<triple>/bin/<tool>`
3. Fall back to `which <tool>` (search PATH)

This is a standalone function `find_llvm_tool(tool_name: &str, cli_override: Option<&str>) -> Result<String>`.

### Per-Block Analysis Flow

`CoverageAnalyzer::analyze_block(profraw_path, block_number, block_hash) -> Result<AnalysisResult>`

1. **Generate tmp profdata:**
   ```
   llvm-profdata merge -sparse <profraw_path> -o <coverage_dir>/tmp_block_<N>.profdata
   ```

2. **Export coverage JSON:**
   ```
   llvm-cov export <binary> --instr-profile=<tmp.profdata> --ignore-filename-regex='(?!.*mega-evm)'
   ```

3. **Parse JSON:** Extract `data[0].files[]` where filename contains `mega-evm`. For each file, walk segment pairs to compute covered and instrumented lines (same algorithm as Python `segments_to_covered_lines`). Build `HashSet<(normalized_filename, line_number)>`.

4. **Diff:** `new_lines = block_covered_set.difference(&self.global_covered_set)`

5. **If new lines found:**
   - Merge: `llvm-profdata merge -sparse <merged.profdata> <tmp.profdata> -o <merged.profdata>`
     - If `merged.profdata` doesn't exist yet, just rename tmp to merged
   - Update `self.global_covered_set` with new lines
   - Record `ContributingBlock` with details
   - Update persistent output files
   - Delete only the profraw (keep the merged profdata)
   - Delete tmp profdata

6. **If no new lines:**
   - Delete profraw and tmp profdata
   - Log skip

### Startup Recovery

On initialization, `CoverageAnalyzer::new()` checks if `results_dir` already has data:

1. If `contributing_blocks.json` exists → load contributing block list
2. If `merged.profdata` exists → run `llvm-cov export` to rebuild `global_covered_set`
3. If `coverage_summary.json` exists → load `total_blocks_analyzed` counter
4. Log the recovered baseline: "Recovered coverage state: X/Y lines (Z%), N contributing blocks from M total analyzed"

This allows the validator to be restarted without losing progress.

### Output Files (`merged_results/`)

| File | Format | Content |
|------|--------|---------|
| `merged.profdata` | Binary (LLVM) | All contributing blocks' profiles merged |
| `contributing_blocks.json` | JSON array | Ordered list of `ContributingBlock` records |
| `coverage_summary.json` | JSON object | `{ total_instrumented, total_covered, coverage_pct, contributing_block_count, total_blocks_analyzed }` |
| `set_cover_blocks.txt` | Plain text | One block number per line (compatible with existing tooling) |

Files are updated atomically (write to tmp + rename) to avoid corruption on crash.

### CLI Parameters

New flags added to `CommandLineArgs`:

```
--coverage-analyze              Enable inline coverage analysis (requires --coverage)
--coverage-results-dir <path>   Output directory for merged results (default: ./merged_results)
--coverage-binary <path>        Path to instrumented binary (default: std::env::current_exe())
--llvm-profdata <path>          Path to llvm-profdata (default: auto-detect)
--llvm-cov <path>               Path to llvm-cov (default: auto-detect)
```

`--coverage-analyze` implies `--coverage` (if not already set).

### Log Output

Each block produces exactly one log line:

```
[Coverage] Block 10001452 (0xabc...): +2281 new lines → 96.33% coverage (2281/2368)
[Coverage] Block 10001453 (0xdef...): no new coverage → 96.33% (2281/2368), skipped
[Coverage] Block 7301261  (0x123...): +46 new lines → 98.27% coverage (2327/2368)
```

On startup recovery:
```
[Coverage] Recovered: 2327/2368 lines (98.27%), 2 contributing blocks from 1500 analyzed
```

### Integration Point

In `validate_one()` (main.rs), after the existing coverage write block (lines 659-675):

```rust
// Existing: write profraw
if let (Some(cov_state), Some(cov_bytes)) = (coverage, coverage_data) {
    cov_state.write_block_coverage(..., &cov_bytes)?;

    // NEW: inline analysis
    if let Some(analyzer) = coverage_analyzer {
        let profraw_path = cov_state.config.coverage_dir
            .join(format!("block_{block_number}_{block_hash:#x}.profraw"));
        analyzer.lock().unwrap().analyze_block(
            &profraw_path, block_number, block_hash
        )?;
    }
}
```

`CoverageAnalyzer` is wrapped in `Arc<Mutex<>>` (same pattern as single-worker, so no contention).

### Error Handling

- LLVM tool failures (process exit code != 0): log warning with stderr, skip this block, continue
- JSON parse failures: log warning, skip block, continue
- File I/O failures on output: propagate as error (these indicate a serious problem)
- The validator never stops due to a coverage analysis failure

### Testing Strategy

- Unit tests for JSON segment parsing (port Python test cases)
- Unit tests for LLVM tool discovery
- Integration test: mock llvm-profdata/llvm-cov with shell scripts that produce known output
- Manual E2E test: run validator with `--coverage-analyze` on a few blocks

## Out of Scope

- HTML report generation (can still use `llvm-cov show` offline with `merged.profdata`)
- Greedy set cover reordering (the inline approach naturally records in discovery order, which is the relevant metric for continuous monitoring)
- Multi-worker coverage mode
- Replacing the Python analyzer (it remains available for batch/offline analysis)
