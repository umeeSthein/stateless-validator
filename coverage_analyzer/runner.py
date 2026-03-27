import sys
from concurrent.futures import ProcessPoolExecutor, as_completed
from pathlib import Path

from .config import resolve_tools
from .coverage import process_single_block, process_block_from_profdata
from .profdata import discover_profraw_files, merge_multiple
from .report import (
    generate_html_report,
    write_per_block_csv,
    write_per_file_csv,
    write_set_cover_report,
)
from .setcover import greedy_set_cover, greedy_set_cover_reverse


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


def run_merge_covers(args):
    """Merge multiple set_cover_blocks.txt, re-extract coverage from profdata,
    and find the minimal unified block set (preferring higher block numbers)."""

    # 1. Resolve LLVM tools
    print("==> Resolving LLVM tools...")
    llvm_profdata, llvm_cov = resolve_tools(args)
    print(f"    llvm-profdata: {llvm_profdata}")
    print(f"    llvm-cov:      {llvm_cov}")

    # 2. Read block numbers from all set_cover_blocks.txt files
    all_block_numbers = set()
    for filepath in args.set_cover_files:
        with open(filepath) as f:
            for line in f:
                line = line.strip()
                if line:
                    all_block_numbers.add(int(line))
    print(f"==> Read {len(all_block_numbers)} unique block numbers from {len(args.set_cover_files)} files")

    # 3. Locate profdata files across all provided directories
    block_profdata = {}  # block_number -> profdata path
    for d in args.profdata_dirs:
        pd = Path(d)
        for block_num in all_block_numbers:
            if block_num in block_profdata:
                continue
            candidate = pd / f"block_{block_num}.profdata"
            if candidate.exists():
                block_profdata[block_num] = str(candidate)

    missing = all_block_numbers - set(block_profdata.keys())
    if missing:
        print(f"WARNING: {len(missing)} blocks have no profdata: {sorted(missing)[:10]}...")
    print(f"    Found profdata for {len(block_profdata)} blocks")

    # 4. Process blocks in parallel (export coverage from existing profdata)
    print(f"==> Extracting coverage for {len(block_profdata)} blocks with {args.workers} workers...")
    results = []
    with ProcessPoolExecutor(max_workers=args.workers) as pool:
        futures = {}
        for block_num, profdata_path in block_profdata.items():
            future = pool.submit(
                process_block_from_profdata,
                llvm_cov, args.binary, args.sources_regex,
                block_num, profdata_path,
            )
            futures[future] = block_num

        done = 0
        total = len(futures)
        for future in as_completed(futures):
            result = future.result()
            results.append(result)
            done += 1
            if done % 20 == 0 or done == total:
                print(f"    Processed {done}/{total} blocks")

    errors = [r for r in results if r.error]
    ok = [r for r in results if not r.error]
    print(f"    Success: {len(ok)}, Errors: {len(errors)}")
    if errors:
        for e in errors[:5]:
            print(f"      block {e.block_number}: {e.error}")
        if len(errors) > 5:
            print(f"      ... and {len(errors) - 5} more")

    # 5. Build universe and run reverse greedy set cover
    print("==> Computing greedy set cover (preferring higher block numbers)...")
    universe = set()
    block_sets = {}
    for r in ok:
        universe |= r.covered_set
        block_sets[r.block_number] = r.covered_set

    selection = greedy_set_cover_reverse(universe, block_sets)

    # 6. Write reports
    output_dir = Path(args.output_dir)
    output_dir.mkdir(parents=True, exist_ok=True)

    per_block_csv = output_dir / "per_block_coverage.csv"
    write_per_block_csv(results, per_block_csv)
    print(f"==> Wrote {per_block_csv}")

    report_path, blocks_path = write_set_cover_report(selection, results, output_dir)
    print(f"==> Wrote {report_path}")
    print(f"==> Wrote {blocks_path}")
    print(f"    Selected {len(selection)} blocks to cover {len(universe)} lines")
    if selection:
        print(f"    Final cumulative coverage: {selection[-1][2]:.2f}%")

    # 7. Optional HTML report
    if args.html_report and selection:
        print("==> Merging selected blocks for HTML report...")
        selected_profdata_paths = [block_profdata[bn] for bn, _, _ in selection if bn in block_profdata]

        merged_path = str(output_dir / "merged.profdata")
        merge_multiple(llvm_profdata, selected_profdata_paths, merged_path)
        print(f"    Merged {len(selected_profdata_paths)} profdata -> {merged_path}")

        html_dir = str(output_dir / "html")
        print(f"==> Generating HTML report at {html_dir}...")
        generate_html_report(llvm_cov, args.binary, merged_path, args.sources_regex, html_dir)
        print(f"==> HTML report ready at {html_dir}/index.html")

    print("==> Done!")
