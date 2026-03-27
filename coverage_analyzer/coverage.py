import json
import subprocess
from dataclasses import dataclass, field


@dataclass
class BlockCoverage:
    block_number: int
    block_hash: str
    profdata_path: str
    total_lines: int = 0
    covered_lines: int = 0
    coverage_pct: float = 0.0
    covered_set: frozenset = field(default_factory=frozenset)
    error: str | None = None


def export_coverage_json(llvm_cov, binary, profdata, sources_regex):
    """Run llvm-cov export and return parsed JSON dict."""
    cmd = [
        llvm_cov, "export",
        binary,
        f"--instr-profile={profdata}",
    ]
    if sources_regex:
        # Use --ignore-filename-regex with negative lookahead to keep only matching files
        cmd.append(f"--ignore-filename-regex=(?!.*{sources_regex})")
    result = subprocess.run(cmd, capture_output=True, text=True, check=True)
    return json.loads(result.stdout)


def segments_to_covered_lines(segments):
    """Extract covered and instrumented line sets from llvm-cov segments.

    Each segment is [line, col, count, hasCount, isRegionEntry, ...].
    We walk adjacent pairs: for each pair (s_i, s_{i+1}), lines from
    s_i.line to s_{i+1}.line (exclusive of end if col==1) are covered
    when s_i.count > 0.
    """
    covered = set()
    instrumented = set()

    for i in range(len(segments) - 1):
        seg = segments[i]
        next_seg = segments[i + 1]
        line_start = seg[0]
        count = seg[2]
        has_count = seg[3]

        if not has_count:
            continue

        line_end = next_seg[0]
        # If next segment starts at column 1, the previous region doesn't
        # include that line
        if next_seg[1] == 1:
            line_end -= 1

        for line in range(line_start, line_end + 1):
            instrumented.add(line)
            if count > 0:
                covered.add(line)

    return covered, instrumented


def _normalize_filename(name):
    """Truncate path to start from crates/mega-evm/."""
    marker = "crates/mega-evm/"
    idx = name.find(marker)
    if idx != -1:
        return name[idx:]
    return name


def parse_block_coverage(json_data):
    """Parse llvm-cov export JSON into per-file coverage data.

    Returns (covered_set, total_lines, covered_lines) where
    covered_set is a frozenset of (filename, line_number).
    """
    covered_set = set()
    total_lines = 0
    covered_count = 0

    data = json_data.get("data", [])
    if not data:
        return frozenset(), 0, 0

    for file_info in data[0].get("files", []):
        filename = file_info.get("filename", "")
        if "mega-evm" not in filename:
            continue
        norm_name = _normalize_filename(filename)
        segments = file_info.get("segments", [])
        covered, instrumented = segments_to_covered_lines(segments)
        total_lines += len(instrumented)
        covered_count += len(covered)
        for line in covered:
            covered_set.add((norm_name, line))

    return frozenset(covered_set), total_lines, covered_count


def process_single_block(llvm_profdata, llvm_cov, binary, sources_regex,
                         block_number, block_hash, profraw_path, profdata_dir,
                         skip_merge):
    """Complete pipeline for a single block: merge -> export -> parse.

    All exceptions are caught and stored in BlockCoverage.error.
    """
    from .profdata import merge_profraw_to_profdata

    profdata_path = str(profdata_dir / f"block_{block_number}.profdata")
    try:
        merge_profraw_to_profdata(llvm_profdata, profraw_path, profdata_path,
                                  skip_if_exists=skip_merge)
        json_data = export_coverage_json(llvm_cov, binary, profdata_path, sources_regex)
        covered_set, total_lines, covered_lines = parse_block_coverage(json_data)
        pct = (covered_lines / total_lines * 100) if total_lines > 0 else 0.0
        return BlockCoverage(
            block_number=block_number,
            block_hash=block_hash,
            profdata_path=profdata_path,
            total_lines=total_lines,
            covered_lines=covered_lines,
            coverage_pct=pct,
            covered_set=covered_set,
        )
    except Exception as e:
        return BlockCoverage(
            block_number=block_number,
            block_hash=block_hash,
            profdata_path=profdata_path,
            error=str(e),
        )


def process_block_from_profdata(llvm_cov, binary, sources_regex,
                                block_number, profdata_path):
    """Process a block from an existing .profdata file (no merge needed).

    All exceptions are caught and stored in BlockCoverage.error.
    """
    try:
        json_data = export_coverage_json(llvm_cov, binary, profdata_path, sources_regex)
        covered_set, total_lines, covered_lines = parse_block_coverage(json_data)
        pct = (covered_lines / total_lines * 100) if total_lines > 0 else 0.0
        return BlockCoverage(
            block_number=block_number,
            block_hash="",
            profdata_path=profdata_path,
            total_lines=total_lines,
            covered_lines=covered_lines,
            coverage_pct=pct,
            covered_set=covered_set,
        )
    except Exception as e:
        return BlockCoverage(
            block_number=block_number,
            block_hash="",
            profdata_path=profdata_path,
            error=str(e),
        )
