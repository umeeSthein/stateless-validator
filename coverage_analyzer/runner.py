import sys
from concurrent.futures import ProcessPoolExecutor, as_completed
from pathlib import Path

from .config import resolve_tools
from .coverage import process_single_block
from .profdata import discover_profraw_files, merge_multiple
from .report import (
    generate_html_report,
    write_per_block_csv,
    write_per_file_csv,
    write_set_cover_report,
)
from .setcover import greedy_set_cover


def run_analysis(args):
    # 1. Resolve LLVM tools
    print("==> Resolving LLVM tools...")
    llvm_profdata, llvm_cov = resolve_tools(args)
    print(f"    llvm-profdata: {llvm_profdata}")
    print(f"    llvm-cov:      {llvm_cov}")

    # 2. Discover profraw files
    print(f"==> Scanning {args.profraw_dir} for profraw files...")
    blocks = discover_profraw_files(args.profraw_dir)
    if not blocks:
        print("ERROR: No profraw files found.", file=sys.stderr)
        sys.exit(1)
    print(f"    Found {len(blocks)} profraw files")

    # 3. Prepare output directories
    output_dir = Path(args.output_dir)
    profdata_dir = output_dir / "profdata"
    profdata_dir.mkdir(parents=True, exist_ok=True)

    # 4. Process blocks in parallel
    print(f"==> Processing {len(blocks)} blocks with {args.workers} workers...")
    results = []
    with ProcessPoolExecutor(max_workers=args.workers) as pool:
        futures = {}
        for block_number, block_hash, profraw_path in blocks:
            future = pool.submit(
                process_single_block,
                llvm_profdata, llvm_cov, args.binary, args.sources_regex,
                block_number, block_hash, profraw_path, profdata_dir,
                args.skip_merge,
            )
            futures[future] = block_number

        done = 0
        total = len(futures)
        for future in as_completed(futures):
            result = future.result()
            results.append(result)
            done += 1
            if done % 50 == 0 or done == total:
                print(f"    Processed {done}/{total} blocks")

    # Count errors
    errors = [r for r in results if r.error]
    ok = [r for r in results if not r.error]
    print(f"    Success: {len(ok)}, Errors: {len(errors)}")
    if errors:
        for e in errors[:5]:
            print(f"      block {e.block_number}: {e.error}")
        if len(errors) > 5:
            print(f"      ... and {len(errors) - 5} more")

    # 5. Write per-block CSV
    per_block_csv = output_dir / "per_block_coverage.csv"
    write_per_block_csv(results, per_block_csv)
    print(f"==> Wrote {per_block_csv}")

    # 6. Write per-file CSV
    per_file_csv = output_dir / "per_file_coverage.csv"
    write_per_file_csv(results, per_file_csv)
    print(f"==> Wrote {per_file_csv}")

    # 7. Set cover
    print("==> Computing greedy set cover...")
    universe = set()
    block_sets = {}
    for r in ok:
        universe |= r.covered_set
        block_sets[r.block_number] = r.covered_set

    selection = greedy_set_cover(universe, block_sets)
    report_path, blocks_path = write_set_cover_report(selection, results, output_dir)
    print(f"==> Wrote {report_path}")
    print(f"==> Wrote {blocks_path}")
    print(f"    Selected {len(selection)} blocks to cover {len(universe)} lines")
    if selection:
        print(f"    Final cumulative coverage: {selection[-1][2]:.2f}%")

    # 8. Optional: merge selected blocks and generate HTML
    if args.html_report and selection:
        print("==> Merging selected blocks for HTML report...")
        selected_profdata_paths = []
        for block_num, _, _ in selection:
            pd = profdata_dir / f"block_{block_num}.profdata"
            if pd.exists():
                selected_profdata_paths.append(str(pd))

        merged_path = str(output_dir / "merged.profdata")
        merge_multiple(llvm_profdata, selected_profdata_paths, merged_path)
        print(f"    Merged {len(selected_profdata_paths)} profdata -> {merged_path}")

        html_dir = str(output_dir / "html")
        print(f"==> Generating HTML report at {html_dir}...")
        generate_html_report(llvm_cov, args.binary, merged_path, args.sources_regex, html_dir)
        print(f"==> HTML report ready at {html_dir}/index.html")

    print("==> Done!")
