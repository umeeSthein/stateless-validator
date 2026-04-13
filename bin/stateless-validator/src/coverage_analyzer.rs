//! Inline coverage analyzer — analyzes each block's coverage contribution in real time.
//!
//! After each block validation produces a `.profraw` file, this module:
//! 1. Converts it to `.profdata` via `llvm-profdata`
//! 2. Exports coverage JSON via `llvm-cov`
//! 3. Parses the JSON to extract covered lines for mega-evm
//! 4. Diffs against a global covered set and merges if new coverage is found
//!
//! Requires `llvm-profdata` and `llvm-cov` to be available (auto-detected or specified via CLI).

use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use eyre::{Result, ensure, eyre};
use serde::{Deserialize, Serialize};
use tracing::info;

/// Locate an LLVM tool binary.
///
/// Search order:
/// 1. CLI override (if provided)
/// 2. `rustc --print sysroot` → `lib/rustlib/<triple>/bin/<tool>`
/// 3. `which <tool>` (PATH search)
pub fn find_llvm_tool(tool_name: &str, cli_override: Option<&str>) -> Result<String> {
    // 1. Explicit CLI override
    if let Some(path) = cli_override {
        ensure!(
            Path::new(path).is_file(),
            "Specified {tool_name} not found: {path}"
        );
        return Ok(path.to_string());
    }

    // 2. Search in rustc sysroot
    if let Some(path) = find_in_sysroot(tool_name) {
        return Ok(path);
    }

    // 3. Fall back to PATH
    if let Some(path) = which(tool_name) {
        return Ok(path);
    }

    Err(eyre!(
        "Cannot find {tool_name}. Install the LLVM toolchain or pass --{tool_name} explicitly."
    ))
}

/// Search for a tool inside the rustc sysroot.
fn find_in_sysroot(tool_name: &str) -> Option<String> {
    let output = Command::new("rustc")
        .args(["--print", "sysroot"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let sysroot = PathBuf::from(String::from_utf8_lossy(&output.stdout).trim());
    let rustlib = sysroot.join("lib").join("rustlib");

    // Try to find the tool under any target triple
    for entry in fs::read_dir(&rustlib).ok()? {
        let entry = entry.ok()?;
        let candidate = entry.path().join("bin").join(tool_name);
        if candidate.is_file() {
            return Some(candidate.to_string_lossy().into_owned());
        }
    }
    None
}

/// Simple PATH lookup using `which` (Unix) or `where` (Windows).
fn which(tool_name: &str) -> Option<String> {
    let cmd = if cfg!(windows) { "where" } else { "which" };
    let output = Command::new(cmd).arg(tool_name).output().ok()?;
    if output.status.success() {
        let path = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if !path.is_empty() {
            return Some(path);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Coverage JSON parsing (mirrors Python coverage_analyzer/coverage.py)
// ---------------------------------------------------------------------------

/// Parsed result from `llvm-cov export` — we only need the parts we use.
#[derive(Deserialize)]
struct LlvmCovExport {
    data: Vec<LlvmCovData>,
}

#[derive(Deserialize)]
struct LlvmCovData {
    files: Vec<LlvmCovFile>,
}

#[derive(Deserialize)]
struct LlvmCovFile {
    filename: String,
    segments: Vec<Vec<serde_json::Value>>,
}

/// Normalize an absolute path to start from `crates/mega-evm/`.
fn normalize_filename(name: &str) -> &str {
    const MARKER: &str = "crates/mega-evm/";
    if let Some(idx) = name.find(MARKER) {
        &name[idx..]
    } else {
        name
    }
}

/// Walk adjacent segment pairs and extract covered + instrumented line numbers.
///
/// Each segment is `[line, col, count, hasCount, isRegionEntry, ...]`.
/// For each pair `(seg_i, seg_{i+1})`, lines from `seg_i.line` to `seg_{i+1}.line`
/// (exclusive of end if col==1) are covered when `seg_i.count > 0`.
fn segments_to_covered_lines(segments: &[Vec<serde_json::Value>]) -> (HashSet<u32>, HashSet<u32>) {
    let mut covered = HashSet::new();
    let mut instrumented = HashSet::new();

    for i in 0..segments.len().saturating_sub(1) {
        let seg = &segments[i];
        let next_seg = &segments[i + 1];

        let line_start = match seg[0].as_u64() {
            Some(v) => v as u32,
            None => continue,
        };
        let count = match seg[2].as_u64() {
            Some(v) => v,
            None => continue,
        };
        let has_count = match seg[3].as_bool().or_else(|| seg[3].as_u64().map(|v| v != 0)) {
            Some(v) => v,
            None => continue,
        };

        if !has_count {
            continue;
        }

        let mut line_end = match next_seg[0].as_u64() {
            Some(v) => v as u32,
            None => continue,
        };
        let next_col = next_seg[1].as_u64().unwrap_or(0) as u32;

        // If next segment starts at column 1, the previous region doesn't include that line
        if next_col == 1 && line_end > 0 {
            line_end -= 1;
        }

        for line in line_start..=line_end {
            instrumented.insert(line);
            if count > 0 {
                covered.insert(line);
            }
        }
    }

    (covered, instrumented)
}

/// Parsed coverage result: (covered_set, total_instrumented, total_covered).
type CoverageParseResult = (HashSet<(String, u32)>, usize, usize);

/// Parse `llvm-cov export` JSON output into a set of covered `(filename, line)` pairs.
///
/// Only files whose path contains `mega-evm` are included.
/// Returns `(covered_set, total_instrumented_lines, total_covered_lines)`.
fn parse_coverage_json(json_bytes: &[u8]) -> Result<CoverageParseResult> {
    let export: LlvmCovExport = serde_json::from_slice(json_bytes)?;

    let mut covered_set: HashSet<(String, u32)> = HashSet::new();
    let mut total_instrumented = 0usize;
    let mut total_covered = 0usize;

    let data = match export.data.first() {
        Some(d) => d,
        None => return Ok((covered_set, 0, 0)),
    };

    for file in &data.files {
        if !file.filename.contains("mega-evm") {
            continue;
        }
        let norm_name = normalize_filename(&file.filename);
        let (covered, instrumented) = segments_to_covered_lines(&file.segments);
        total_instrumented += instrumented.len();
        total_covered += covered.len();
        for line in &covered {
            covered_set.insert((norm_name.to_string(), *line));
        }
    }

    Ok((covered_set, total_instrumented, total_covered))
}

// ---------------------------------------------------------------------------
// Persistence types
// ---------------------------------------------------------------------------

/// Record of a block that contributed new mega-evm coverage.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContributingBlock {
    pub block_number: u64,
    pub block_hash: String,
    pub new_lines_count: usize,
    pub cumulative_covered: usize,
    pub cumulative_coverage_pct: f64,
    pub new_lines_detail: Vec<(String, u32)>,
    /// Full covered set for this block — used for redundancy checks.
    /// Skipped during serialization (rebuilt from profdata on recovery).
    #[serde(skip)]
    pub covered_set: HashSet<(String, u32)>,
}

/// Summary persisted to `coverage_summary.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CoverageSummary {
    pub total_instrumented: usize,
    pub total_covered: usize,
    pub coverage_pct: f64,
    pub contributing_block_count: usize,
    pub total_blocks_analyzed: u64,
}

// ---------------------------------------------------------------------------
// CoverageAnalyzer
// ---------------------------------------------------------------------------

/// Inline coverage analyzer that runs after each block validation.
pub struct CoverageAnalyzer {
    llvm_profdata: String,
    llvm_cov: String,
    binary_path: String,
    results_dir: PathBuf,
    merged_profdata_path: PathBuf,
    block_profdata_dir: PathBuf,
    global_covered_set: HashSet<(String, u32)>,
    total_instrumented_lines: usize,
    contributing_blocks: Vec<ContributingBlock>,
    total_blocks_analyzed: u64,
}

impl CoverageAnalyzer {
    /// Create a new analyzer, recovering state from disk if available.
    pub fn new(
        llvm_profdata: String,
        llvm_cov: String,
        binary_path: String,
        results_dir: PathBuf,
    ) -> Result<Self> {
        fs::create_dir_all(&results_dir)?;
        let merged_profdata_path = results_dir.join("merged.profdata");
        let block_profdata_dir = results_dir.join("block_profdata");
        fs::create_dir_all(&block_profdata_dir)?;

        let mut analyzer = Self {
            llvm_profdata,
            llvm_cov,
            binary_path,
            results_dir,
            merged_profdata_path,
            block_profdata_dir,
            global_covered_set: HashSet::new(),
            total_instrumented_lines: 0,
            contributing_blocks: Vec::new(),
            total_blocks_analyzed: 0,
        };

        analyzer.recover_state()?;
        Ok(analyzer)
    }

    /// Recover previous state from disk files in results_dir.
    fn recover_state(&mut self) -> Result<()> {
        let blocks_path = self.results_dir.join("contributing_blocks.json");
        let summary_path = self.results_dir.join("coverage_summary.json");

        // Load contributing blocks list
        if blocks_path.is_file() {
            let data = fs::read_to_string(&blocks_path)?;
            self.contributing_blocks = serde_json::from_str(&data)?;
        }

        // Load summary to recover total_blocks_analyzed
        if summary_path.is_file() {
            let data = fs::read_to_string(&summary_path)?;
            let summary: CoverageSummary = serde_json::from_str(&data)?;
            self.total_blocks_analyzed = summary.total_blocks_analyzed;
        }

        // Rebuild each block's covered_set from its individual profdata
        let mut blocks_to_remove = Vec::new();
        for (i, block) in self.contributing_blocks.iter_mut().enumerate() {
            let profdata_path = self.block_profdata_dir.join(format!("block_{}.profdata", block.block_number));
            if !profdata_path.is_file() {
                tracing::warn!(
                    "[Coverage] Recovery: profdata missing for block {}, removing from contributing set",
                    block.block_number
                );
                blocks_to_remove.push(i);
                continue;
            }
            match export_coverage_json_static(
                &self.llvm_cov, &self.binary_path, &profdata_path,
            ) {
                Ok(json_bytes) => {
                    let (covered_set, total_inst, _) = parse_coverage_json(&json_bytes)?;
                    block.covered_set = covered_set;
                    if self.total_instrumented_lines == 0 && total_inst > 0 {
                        self.total_instrumented_lines = total_inst;
                    }
                }
                Err(e) => {
                    tracing::warn!(
                        "[Coverage] Recovery: failed to parse profdata for block {}: {e}, removing",
                        block.block_number
                    );
                    blocks_to_remove.push(i);
                }
            }
        }

        // Remove blocks with missing/broken profdata (reverse order to preserve indices)
        for i in blocks_to_remove.into_iter().rev() {
            self.contributing_blocks.remove(i);
        }

        // Rebuild global_covered_set from all surviving blocks
        self.global_covered_set.clear();
        for block in &self.contributing_blocks {
            self.global_covered_set.extend(block.covered_set.iter().cloned());
        }

        if !self.contributing_blocks.is_empty() {
            info!(
                "[Coverage] Recovered: {}/{} lines ({:.2}%), {} contributing blocks from {} analyzed",
                self.global_covered_set.len(),
                self.total_instrumented_lines,
                self.coverage_pct(),
                self.contributing_blocks.len(),
                self.total_blocks_analyzed,
            );
        }

        Ok(())
    }

    /// Run `llvm-cov export` and return the raw JSON bytes.
    fn export_coverage_json(&self, profdata_path: &Path) -> Result<Vec<u8>> {
        export_coverage_json_static(&self.llvm_cov, &self.binary_path, profdata_path)
    }

    /// Analyze a single block's coverage contribution.
    ///
    /// Returns `Ok(true)` if this block contributed new coverage, `Ok(false)` otherwise.
    pub fn analyze_block(
        &mut self,
        profraw_path: &Path,
        block_number: u64,
        block_hash: &str,
    ) -> Result<bool> {
        self.total_blocks_analyzed += 1;

        // Step 1: profraw → tmp profdata
        let tmp_profdata = self.results_dir.join(format!("tmp_block_{block_number}.profdata"));
        self.merge_profraw_to_profdata(profraw_path, &tmp_profdata)?;

        // Step 2: Export coverage JSON
        let json_bytes = match self.export_coverage_json(&tmp_profdata) {
            Ok(b) => b,
            Err(e) => {
                tracing::warn!("[Coverage] Block {block_number}: llvm-cov export failed: {e}");
                let _ = fs::remove_file(&tmp_profdata);
                let _ = fs::remove_file(profraw_path);
                return Ok(false);
            }
        };

        // Step 3: Parse JSON
        let (block_covered_set, total_inst, _) = parse_coverage_json(&json_bytes)?;
        if self.total_instrumented_lines == 0 && total_inst > 0 {
            self.total_instrumented_lines = total_inst;
        }

        // Step 4: Diff against global set
        let new_lines: Vec<(String, u32)> = block_covered_set
            .difference(&self.global_covered_set)
            .cloned()
            .collect();

        if new_lines.is_empty() {
            // No new coverage — clean up
            info!(
                "[Coverage] Block {} ({}): no new coverage -> {:.2}% ({}/{}), skipped",
                block_number,
                block_hash,
                self.coverage_pct(),
                self.global_covered_set.len(),
                self.total_instrumented_lines,
            );
            let _ = fs::remove_file(&tmp_profdata);
            let _ = fs::remove_file(profraw_path);
            return Ok(false);
        }

        // Step 5: New coverage found — save block profdata for future redundancy checks
        let block_profdata_path = self.block_profdata_dir.join(format!("block_{block_number}.profdata"));
        fs::rename(&tmp_profdata, &block_profdata_path)?;

        // Merge into accumulated merged.profdata
        self.merge_into_merged_profdata(&block_profdata_path)?;

        // Update in-memory state
        let new_count = new_lines.len();
        for item in &new_lines {
            self.global_covered_set.insert(item.clone());
        }

        let cumulative_pct = self.coverage_pct();
        self.contributing_blocks.push(ContributingBlock {
            block_number,
            block_hash: block_hash.to_string(),
            new_lines_count: new_count,
            cumulative_covered: self.global_covered_set.len(),
            cumulative_coverage_pct: cumulative_pct,
            new_lines_detail: new_lines,
            covered_set: block_covered_set,
        });

        info!(
            "[Coverage] Block {} ({}): +{} new lines -> {:.2}% coverage ({}/{})",
            block_number,
            block_hash,
            new_count,
            cumulative_pct,
            self.global_covered_set.len(),
            self.total_instrumented_lines,
        );

        // Step 6: Eliminate blocks made redundant by this new addition
        self.eliminate_redundant_blocks()?;

        // Step 7: Persist to disk
        self.save_results()?;

        // Clean up profraw (block profdata is retained in block_profdata/)
        let _ = fs::remove_file(profraw_path);

        Ok(true)
    }

    fn coverage_pct(&self) -> f64 {
        if self.total_instrumented_lines == 0 {
            0.0
        } else {
            self.global_covered_set.len() as f64 / self.total_instrumented_lines as f64 * 100.0
        }
    }

    /// Recompute the minimum contributing set using the greedy set cover algorithm.
    ///
    /// Each round picks the block that covers the most **uncovered** lines, until all
    /// lines in `global_covered_set` are covered. Blocks not selected are evicted
    /// (profdata deleted). This produces a near-optimal minimum set (greedy gives a
    /// ln(n)-approximation).
    fn eliminate_redundant_blocks(&mut self) -> Result<()> {
        if self.contributing_blocks.len() <= 1 {
            return Ok(());
        }

        let target = self.global_covered_set.clone();
        let mut uncovered = target.clone();
        let mut selected_indices = Vec::new();
        let mut remaining: Vec<usize> = (0..self.contributing_blocks.len()).collect();

        // Greedy: each round, pick the block covering the most uncovered lines
        while !uncovered.is_empty() && !remaining.is_empty() {
            let best_pos = remaining
                .iter()
                .enumerate()
                .max_by_key(|&(_, &idx)| {
                    self.contributing_blocks[idx]
                        .covered_set
                        .intersection(&uncovered)
                        .count()
                })
                .map(|(pos, _)| pos);

            let Some(best_pos) = best_pos else { break };
            let best_idx = remaining.remove(best_pos);
            let contribution = self.contributing_blocks[best_idx]
                .covered_set
                .intersection(&uncovered)
                .count();

            if contribution == 0 {
                // No remaining block covers any uncovered line — done
                break;
            }

            // Remove newly covered lines from uncovered set
            for line in &self.contributing_blocks[best_idx].covered_set {
                uncovered.remove(line);
            }
            selected_indices.push(best_idx);
        }

        // Check if any blocks were eliminated
        if selected_indices.len() == self.contributing_blocks.len() {
            return Ok(());
        }

        let selected_set: HashSet<usize> = selected_indices.iter().copied().collect();
        let evicted: Vec<usize> = (0..self.contributing_blocks.len())
            .filter(|i| !selected_set.contains(i))
            .collect();

        for &i in &evicted {
            let block = &self.contributing_blocks[i];
            let profdata_path = self.block_profdata_dir.join(format!("block_{}.profdata", block.block_number));
            info!(
                "[Coverage] Block {} evicted by greedy set cover",
                block.block_number
            );
            let _ = fs::remove_file(&profdata_path);
        }

        // Keep only selected blocks, preserving greedy selection order
        let new_blocks: Vec<ContributingBlock> = selected_indices
            .iter()
            .map(|&i| self.contributing_blocks[i].clone())
            .collect();

        info!(
            "[Coverage] Greedy set cover: {} -> {} blocks",
            self.contributing_blocks.len(),
            new_blocks.len()
        );
        self.contributing_blocks = new_blocks;

        // Rebuild merged.profdata from surviving blocks
        self.rebuild_merged_profdata()?;

        // Recalculate global_covered_set from surviving blocks
        self.global_covered_set.clear();
        for block in &self.contributing_blocks {
            self.global_covered_set.extend(block.covered_set.iter().cloned());
        }

        // Update cumulative stats in greedy selection order
        let mut cumulative_set: HashSet<(String, u32)> = HashSet::new();
        for block in &mut self.contributing_blocks {
            let new_count = block.covered_set.difference(&cumulative_set).count();
            cumulative_set.extend(block.covered_set.iter().cloned());
            block.new_lines_count = new_count;
            block.cumulative_covered = cumulative_set.len();
            block.cumulative_coverage_pct = if self.total_instrumented_lines > 0 {
                cumulative_set.len() as f64 / self.total_instrumented_lines as f64 * 100.0
            } else {
                0.0
            };
        }

        Ok(())
    }

    /// Rebuild `merged.profdata` from all surviving blocks' individual profdata files.
    fn rebuild_merged_profdata(&self) -> Result<()> {
        let profdata_paths: Vec<String> = self.contributing_blocks
            .iter()
            .map(|b| {
                self.block_profdata_dir
                    .join(format!("block_{}.profdata", b.block_number))
                    .display()
                    .to_string()
            })
            .collect();

        if profdata_paths.is_empty() {
            // No surviving blocks — remove merged.profdata
            let _ = fs::remove_file(&self.merged_profdata_path);
            return Ok(());
        }

        let tmp_merged = self.results_dir.join("merged_tmp.profdata");
        let mut args = vec!["merge", "-sparse"];
        args.extend(profdata_paths.iter().map(|s| s.as_str()));
        args.push("-o");
        let tmp_str = tmp_merged.display().to_string();
        args.push(&tmp_str);

        let output = Command::new(&self.llvm_profdata)
            .args(&args)
            .output()
            .map_err(|e| eyre!("Failed to run llvm-profdata merge: {e}"))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let _ = fs::remove_file(&tmp_merged);
            return Err(eyre!("llvm-profdata merge rebuild failed: {stderr}"));
        }

        fs::rename(&tmp_merged, &self.merged_profdata_path)?;
        Ok(())
    }

    /// Convert a single profraw into a profdata file.
    fn merge_profraw_to_profdata(&self, profraw: &Path, profdata_out: &Path) -> Result<()> {
        let output = Command::new(&self.llvm_profdata)
            .args([
                "merge",
                "-sparse",
                &profraw.display().to_string(),
                "-o",
                &profdata_out.display().to_string(),
            ])
            .output()
            .map_err(|e| eyre!("Failed to run llvm-profdata: {e}"))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(eyre!("llvm-profdata merge failed: {stderr}"));
        }
        Ok(())
    }

    /// Merge a block's profdata into the accumulated merged.profdata.
    fn merge_into_merged_profdata(&self, block_profdata: &Path) -> Result<()> {
        if !self.merged_profdata_path.is_file() {
            // First contributing block — just copy
            fs::copy(block_profdata, &self.merged_profdata_path)?;
            return Ok(());
        }

        // Merge into a temp file, then rename (atomic-ish)
        let tmp_merged = self.results_dir.join("merged_tmp.profdata");
        let output = Command::new(&self.llvm_profdata)
            .args([
                "merge",
                "-sparse",
                &self.merged_profdata_path.display().to_string(),
                &block_profdata.display().to_string(),
                "-o",
                &tmp_merged.display().to_string(),
            ])
            .output()
            .map_err(|e| eyre!("Failed to run llvm-profdata merge: {e}"))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let _ = fs::remove_file(&tmp_merged);
            return Err(eyre!("llvm-profdata merge failed: {stderr}"));
        }

        fs::rename(&tmp_merged, &self.merged_profdata_path)?;
        Ok(())
    }

    /// Write all persistent output files atomically.
    fn save_results(&self) -> Result<()> {
        // contributing_blocks.json
        let blocks_json = serde_json::to_string_pretty(&self.contributing_blocks)?;
        atomic_write(&self.results_dir.join("contributing_blocks.json"), blocks_json.as_bytes())?;

        // coverage_summary.json
        let summary = CoverageSummary {
            total_instrumented: self.total_instrumented_lines,
            total_covered: self.global_covered_set.len(),
            coverage_pct: self.coverage_pct(),
            contributing_block_count: self.contributing_blocks.len(),
            total_blocks_analyzed: self.total_blocks_analyzed,
        };
        let summary_json = serde_json::to_string_pretty(&summary)?;
        atomic_write(&self.results_dir.join("coverage_summary.json"), summary_json.as_bytes())?;

        // set_cover_blocks.txt (one block number per line)
        let blocks_txt: String = self
            .contributing_blocks
            .iter()
            .map(|b| b.block_number.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        atomic_write(
            &self.results_dir.join("set_cover_blocks.txt"),
            blocks_txt.as_bytes(),
        )?;

        Ok(())
    }
}

/// Run `llvm-cov export` without requiring `&self`. Used during recovery.
fn export_coverage_json_static(llvm_cov: &str, binary_path: &str, profdata_path: &Path) -> Result<Vec<u8>> {
    let output = Command::new(llvm_cov)
        .args([
            "export",
            binary_path,
            &format!("--instr-profile={}", profdata_path.display()),
            "--ignore-filename-regex=(?!.*mega-evm)",
        ])
        .output()
        .map_err(|e| eyre!("Failed to run llvm-cov: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(eyre!("llvm-cov export failed: {stderr}"));
    }

    Ok(output.stdout)
}

/// Write bytes to a file atomically via write-to-tmp + rename.
fn atomic_write(path: &Path, data: &[u8]) -> Result<()> {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, data)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_segments_to_covered_lines_basic() {
        let segments = vec![
            vec![json!(10), json!(5), json!(1), json!(true), json!(true)],
            vec![json!(13), json!(1), json!(0), json!(true), json!(true)],
        ];
        let (covered, instrumented) = segments_to_covered_lines(&segments);
        assert_eq!(instrumented, HashSet::from([10, 11, 12]));
        assert_eq!(covered, HashSet::from([10, 11, 12]));
    }

    #[test]
    fn test_segments_to_covered_lines_zero_count() {
        let segments = vec![
            vec![json!(5), json!(1), json!(0), json!(true), json!(true)],
            vec![json!(8), json!(1), json!(0), json!(true), json!(true)],
        ];
        let (covered, instrumented) = segments_to_covered_lines(&segments);
        assert_eq!(instrumented, HashSet::from([5, 6, 7]));
        assert!(covered.is_empty());
    }

    #[test]
    fn test_segments_to_covered_lines_col_not_one() {
        let segments = vec![
            vec![json!(10), json!(5), json!(3), json!(true), json!(true)],
            vec![json!(12), json!(10), json!(0), json!(true), json!(true)],
        ];
        let (covered, instrumented) = segments_to_covered_lines(&segments);
        assert_eq!(instrumented, HashSet::from([10, 11, 12]));
        assert_eq!(covered, HashSet::from([10, 11, 12]));
    }

    #[test]
    fn test_normalize_filename() {
        assert_eq!(
            normalize_filename("/home/user/.cargo/registry/src/crates/mega-evm/src/lib.rs"),
            "crates/mega-evm/src/lib.rs"
        );
        assert_eq!(normalize_filename("unrelated/path.rs"), "unrelated/path.rs");
    }

    #[test]
    fn test_parse_coverage_json_filters_mega_evm() {
        let json = serde_json::json!({
            "data": [{
                "files": [
                    {
                        "filename": "/build/crates/mega-evm/src/interpreter.rs",
                        "segments": [
                            [1, 1, 1, true, true],
                            [3, 1, 0, true, true]
                        ]
                    },
                    {
                        "filename": "/build/crates/other-crate/src/lib.rs",
                        "segments": [
                            [1, 1, 5, true, true],
                            [10, 1, 0, true, true]
                        ]
                    }
                ]
            }]
        });
        let bytes = serde_json::to_vec(&json).unwrap();
        let (covered_set, total_inst, total_cov) = parse_coverage_json(&bytes).unwrap();

        assert_eq!(total_inst, 2);
        assert_eq!(total_cov, 2);
        assert!(covered_set.contains(&("crates/mega-evm/src/interpreter.rs".to_string(), 1)));
        assert!(covered_set.contains(&("crates/mega-evm/src/interpreter.rs".to_string(), 2)));
        assert!(!covered_set.iter().any(|(f, _)| f.contains("other-crate")));
    }
}
