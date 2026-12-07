"""Check third-party licenses without assigning a license to Koala itself."""
import argparse
import json
from pathlib import Path
import subprocess
import tempfile

parser = argparse.ArgumentParser()
parser.add_argument("--target", help="limit the dependency graph for a local platform check")
args = parser.parse_args()
command = ["cargo", "metadata", "--locked", "--format-version", "1"]
if args.target:
    command.extend(["--filter-platform", args.target])
metadata = json.loads(subprocess.check_output(command))
# The license policy applies to third-party code. Keep the full resolved graph
# and select every external dependency as a root, including dev dependencies.
members = set(metadata["workspace_members"])
external = [p["id"] for p in metadata["packages"] if p["id"] not in members]
if not external:
    raise SystemExit("Cargo did not resolve any third-party dependencies")
print(f"Checking licenses of {len(external)} dependencies", flush=True)
metadata["workspace_members"] = external
metadata["workspace_default_members"] = external
with tempfile.TemporaryDirectory() as directory:
    path = Path(directory) / "metadata.json"
    path.write_text(json.dumps(metadata), encoding="utf-8")
    subprocess.run(["cargo-deny", "--metadata-path", str(path), "--workspace", "check", "licenses"], check=True)
