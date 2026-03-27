import argparse
import os


def parse_args(argv=None):
    p = argparse.ArgumentParser(
        prog="coverage_analyzer",
        description="Analyze per-block mega-evm code coverage and find the minimal set of blocks.",
    )
    sub = p.add_subparsers(dest="command")

    # ── analyze (existing) ──────────────────────────────────────────
    a = sub.add_parser("analyze", help="Analyze profraw files and compute set cover")
    a.add_argument("--profraw-dir", required=True, help="Directory containing .profraw files")
    a.add_argument("--binary", required=True, help="Path to the instrumented stateless-validator binary")
    a.add_argument("--output-dir", default="./cov_analysis_output", help="Output directory")
    a.add_argument("--llvm-profdata", default=None, help="Path to llvm-profdata (auto-detected if omitted)")
    a.add_argument("--llvm-cov", default=None, help="Path to llvm-cov (auto-detected if omitted)")
    a.add_argument("--sources-regex", default="mega-evm", help="Source file filter regex (default: mega-evm)")
    a.add_argument("--workers", type=int, default=min(os.cpu_count() or 1, 8), help="Parallel workers")
    a.add_argument("--skip-merge", action="store_true", help="Skip merging if profdata exists")
    a.add_argument("--html-report", action="store_true", help="Generate HTML coverage report")

    # ── merge-covers (new) ──────────────────────────────────────────
    m = sub.add_parser("merge-covers", help="Merge multiple set_cover_blocks.txt and find minimal unified set (reverse order)")
    m.add_argument("--set-cover-files", nargs="+", required=True, help="Paths to set_cover_blocks.txt files")
    m.add_argument("--profdata-dirs", nargs="+", required=True, help="Directories containing block_N.profdata files")
    m.add_argument("--binary", required=True, help="Path to the instrumented stateless-validator binary")
    m.add_argument("--output-dir", default="./merged_cover_output", help="Output directory")
    m.add_argument("--llvm-profdata", default=None, help="Path to llvm-profdata (auto-detected if omitted)")
    m.add_argument("--llvm-cov", default=None, help="Path to llvm-cov (auto-detected if omitted)")
    m.add_argument("--sources-regex", default="mega-evm", help="Source file filter regex (default: mega-evm)")
    m.add_argument("--workers", type=int, default=min(os.cpu_count() or 1, 8), help="Parallel workers")
    m.add_argument("--html-report", action="store_true", help="Generate HTML coverage report")

    args = p.parse_args(argv)
    if args.command is None:
        p.print_help()
        p.exit(1)
    return args
