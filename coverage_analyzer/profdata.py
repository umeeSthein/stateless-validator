import re
import subprocess
from pathlib import Path

PROFRAW_RE = re.compile(r"block_(\d+)_(0x[0-9a-f]+)\.profraw$")


def discover_profraw_files(directory):
    """Scan *directory* for profraw files.

    Returns a sorted list of (block_number, block_hash, path) tuples.
    """
    results = []
    for p in Path(directory).iterdir():
        m = PROFRAW_RE.search(p.name)
        if m:
            results.append((int(m.group(1)), m.group(2), str(p)))
    results.sort(key=lambda t: t[0])
    return results


def merge_profraw_to_profdata(llvm_profdata, profraw_path, profdata_path, skip_if_exists=False):
    """Merge a single .profraw into a .profdata file using llvm-profdata merge."""
    if skip_if_exists and Path(profdata_path).exists():
        return profdata_path
    subprocess.run(
        [llvm_profdata, "merge", "-sparse", profraw_path, "-o", profdata_path],
        check=True,
        capture_output=True,
        text=True,
    )
    return profdata_path


def merge_multiple(llvm_profdata, profdata_paths, output_path):
    """Merge multiple .profdata files into one."""
    cmd = [llvm_profdata, "merge", "-sparse"] + list(profdata_paths) + ["-o", output_path]
    subprocess.run(cmd, check=True, capture_output=True, text=True)
    return output_path
