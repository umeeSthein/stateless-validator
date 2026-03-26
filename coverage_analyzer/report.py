import csv
import subprocess
from collections import defaultdict
from pathlib import Path


def write_per_block_csv(results, output_path):
    """Write per-block coverage summary CSV."""
    with open(output_path, "w", newline="") as f:
        writer = csv.writer(f)
        writer.writerow([
            "block_number", "block_hash", "total_lines", "covered_lines",
            "coverage_pct", "error",
        ])
        for r in sorted(results, key=lambda x: x.block_number):
            writer.writerow([
                r.block_number, r.block_hash, r.total_lines, r.covered_lines,
                f"{r.coverage_pct:.2f}", r.error or "",
            ])


def write_per_file_csv(results, output_path):
    """Write per-file aggregated coverage CSV across all blocks."""
    file_covered = defaultdict(set)
    file_instrumented = defaultdict(set)

    for r in results:
        if r.error:
            continue
        for filename, line in r.covered_set:
            file_covered[filename].add(line)

    # We need to also track instrumented lines; approximate from covered_set
    # since we only have covered lines in the frozenset. The total_lines in
    # BlockCoverage is aggregated. For per-file breakdown we just report
    # covered lines per file.
    with open(output_path, "w", newline="") as f:
        writer = csv.writer(f)
        writer.writerow(["file", "covered_lines"])
        for filename in sorted(file_covered.keys()):
            writer.writerow([filename, len(file_covered[filename])])


def write_set_cover_report(selection, results, output_dir):
    """Write set cover report files."""
    report_path = output_dir / "set_cover_report.txt"
    blocks_path = output_dir / "set_cover_blocks.txt"

    # Build a lookup for block info
    block_info = {r.block_number: r for r in results if not r.error}

    with open(report_path, "w") as f:
        f.write("Greedy Set Cover — Minimal Block Selection\n")
        f.write("=" * 60 + "\n\n")
        f.write(f"{'Step':<6} {'Block':<12} {'New Lines':<12} {'Cumulative %':<14}\n")
        f.write("-" * 44 + "\n")
        for i, (block_num, new_lines, cum_pct) in enumerate(selection, 1):
            f.write(f"{i:<6} {block_num:<12} {new_lines:<12} {cum_pct:<14.2f}\n")
        f.write("\n")
        f.write(f"Total blocks selected: {len(selection)}\n")
        if selection:
            f.write(f"Final coverage: {selection[-1][2]:.2f}%\n")

    with open(blocks_path, "w") as f:
        for block_num, _, _ in selection:
            f.write(f"{block_num}\n")

    return report_path, blocks_path


def generate_html_report(llvm_cov, binary, merged_profdata, sources_regex, html_dir):
    """Generate HTML coverage report using llvm-cov show."""
    Path(html_dir).mkdir(parents=True, exist_ok=True)
    cmd = [
        llvm_cov, "show",
        binary,
        f"--instr-profile={merged_profdata}",
        "--format=html",
        f"--output-dir={html_dir}",
    ]
    if sources_regex:
        cmd.append(f"--ignore-filename-regex=(?!.*{sources_regex})")
    subprocess.run(cmd, check=True, capture_output=True, text=True)
