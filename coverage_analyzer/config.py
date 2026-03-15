import platform
import shutil
import subprocess
from pathlib import Path


def _rustc_sysroot():
    try:
        result = subprocess.run(
            ["rustc", "--print", "sysroot"],
            capture_output=True,
            text=True,
            check=True,
        )
        return Path(result.stdout.strip())
    except (subprocess.CalledProcessError, FileNotFoundError):
        return None


def _find_in_sysroot(tool_name):
    sysroot = _rustc_sysroot()
    if sysroot is None:
        return None
    host = platform.machine()
    # Map common machine names to Rust target triples
    machine_map = {
        "x86_64": "x86_64-unknown-linux-gnu",
        "aarch64": "aarch64-unknown-linux-gnu",
        "arm64": "aarch64-apple-darwin",
    }
    system = platform.system().lower()
    if system == "darwin":
        machine_map.update({
            "x86_64": "x86_64-apple-darwin",
            "aarch64": "aarch64-apple-darwin",
            "arm64": "aarch64-apple-darwin",
        })
    triple = machine_map.get(host)
    if triple:
        candidate = sysroot / "lib" / "rustlib" / triple / "bin" / tool_name
        if candidate.is_file():
            return str(candidate)
    # Fallback: glob for any matching triple
    for candidate in (sysroot / "lib" / "rustlib").glob(f"*/bin/{tool_name}"):
        if candidate.is_file():
            return str(candidate)
    return None


def find_tool(tool_name, override=None):
    """Locate an LLVM tool, respecting manual override, sysroot, then PATH."""
    if override:
        p = Path(override)
        if not p.is_file():
            raise FileNotFoundError(f"Specified {tool_name} not found: {override}")
        return str(p)
    found = _find_in_sysroot(tool_name)
    if found:
        return found
    found = shutil.which(tool_name)
    if found:
        return found
    raise FileNotFoundError(
        f"Cannot find {tool_name}. Install the LLVM toolchain or pass --{tool_name} explicitly."
    )


def resolve_tools(args):
    """Return (llvm_profdata_path, llvm_cov_path) from args or auto-detection."""
    profdata = find_tool("llvm-profdata", args.llvm_profdata)
    cov = find_tool("llvm-cov", args.llvm_cov)
    return profdata, cov
