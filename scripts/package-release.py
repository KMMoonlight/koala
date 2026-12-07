"""Build the archive expected by the Apple Silicon Homebrew formula."""
import json
import pathlib
import subprocess
import sys
import tarfile
import tempfile


def output(*command):
    return subprocess.check_output(command, text=True).strip()


def package(tag):
    target = "aarch64-apple-darwin"
    metadata = json.loads(output("cargo", "metadata", "--locked", "--format-version", "1",
                                 "--filter-platform", target))
    packages = metadata["packages"]
    app = next(crate for crate in packages if crate["id"] == metadata["resolve"]["root"])
    version = app["version"]
    if tag != f"v{version}":
        raise SystemExit(f"tag {tag} does not match package version {version}")
    target_dir = pathlib.Path(metadata["target_directory"])
    binary = target_dir / target / "release" / "koala"
    if output(str(binary), "--version") != f"koala {version}":
        raise SystemExit("binary version mismatch")
    archive = target_dir / f"koala-{version}-darwin-arm64.tar.gz"
    with tempfile.TemporaryDirectory(dir=target_dir) as directory:
        stage = pathlib.Path(directory)
        info = stage / "BUILD_INFO.txt"
        info.write_text(f"{tag}\n{target}\n{output('git', 'rev-parse', 'HEAD')}\n"
                        f"{output('rustc', '--version')}\n", encoding="utf-8")
        notices = stage / "THIRD_PARTY_NOTICES.txt"
        with notices.open("w", encoding="utf-8") as file:
            for crate in sorted(packages, key=lambda item: (item["name"], item["version"])):
                if crate["id"] in metadata["workspace_members"]:
                    continue
                print(crate["name"], crate["version"], crate["license"] or "", file=file)
                root = pathlib.Path(crate["manifest_path"]).parent
                files = set(root.glob("LICENSE*")) | set(root.glob("NOTICE*")) | set(root.glob("COPYING*"))
                if crate["license_file"]:
                    files.add(root / crate["license_file"])
                for path in sorted(files):
                    if path.is_file():
                        print(path.read_text(encoding="utf-8", errors="replace"), file=file)
        with tarfile.open(stage / archive.name, "w:gz") as tar:
            for path in [binary, pathlib.Path("config.example.toml"), pathlib.Path("README.md"), info, notices]:
                tar.add(path, arcname=path.name)
            tar.add("docs/guide.md", arcname="docs/guide.md")
        (stage / archive.name).replace(archive)


if __name__ == "__main__":
    package(sys.argv[1])
