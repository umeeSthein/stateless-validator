import argparse
import os


def parse_args(argv=None):
    p = argparse.ArgumentParser(
        prog="coverage_analyzer",
        description="Analyze per-block mega-evm code coverage and find the minimal set of blocks.",
    )
    p.add_argument(
        "--profraw-dir",
        required=True,
        help="Directory containing .profraw files",
    )
    p.add_argument(
        "--binary",
        required=True,
        help="Path to the instrumented stateless-validator binary",
    )
    p.add_argument(
        "--output-dir",
        default="./cov_analysis_output",
        help="Output directory (default: ./cov_analysis_output)",
    )
    p.add_argument(
        "--llvm-profdata",
        default=None,
        help="Path to llvm-profdata (auto-detected if omitted)",
    )
    p.add_argument(
        "--llvm-cov",
        default=None,
        help="Path to llvm-cov (auto-detected if omitted)",
    )
    p.add_argument(
        "--sources-regex",
        default="mega-evm",
        help="Source file filter regex for llvm-cov (default: mega-evm)",
    )
    p.add_argument(
        "--workers",
        type=int,
        default=min(os.cpu_count() or 1, 8),
        help="Number of parallel workers (default: min(cpu_count, 8))",
    )
    p.add_argument(
        "--skip-merge",
        action="store_true",
        help="Skip merging profraw if profdata already exists",
    )
    p.add_argument(
        "--html-report",
        action="store_true",
        help="Generate an HTML coverage report for the selected blocks",
    )
    return p.parse_args(argv)
