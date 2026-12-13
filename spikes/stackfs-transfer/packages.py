"""Build local archives only. Verify the release payloads with the spike present."""
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import tarfile
import tempfile

ROOT = Path(__file__).resolve().parents[2]
TARGET = ROOT / "target"
ENV = os.environ | {"CARGO_TARGET_DIR": str(TARGET), "CARGO_BUILD_JOBS": "2", "RUST_TEST_THREADS": "2",
                    "npm_config_cache": str(TARGET / "stackfs66/npm-cache")}


def run(*args, cwd=ROOT):
    return subprocess.check_output(args, cwd=cwd, env=ENV, text=True, timeout=120)


def verify(archive, expected):
    with tarfile.open(archive) as f:
        files = {Path(*Path(name).parts[1:]) for name in f.getnames()}
    if not {Path(p) for p in expected} <= files:
        raise RuntimeError("incomplete package")
    leaked = [p for p in files if "spikes" in p.parts or "stackfs-transfer" in p.parts]
    if leaked:
        raise RuntimeError(f"spike packaged: {leaked}")
    print(f"{archive.name}: {len(files)} entries, no spikes")


def main():
    manifest = json.loads((ROOT / "npm/package.json").read_text())
    run("cargo", "+1.93.1", "package", "--locked", "--allow-dirty", "--no-verify", "--offline")
    verify(TARGET / "package" / f"stack-{manifest['version']}.crate", ["Cargo.toml", "src/main.rs"])
    with tempfile.TemporaryDirectory(dir=TARGET) as tmp:
        # Exercise the actual assembler with synthetic binaries without changing npm/.
        stage = Path(tmp)
        shutil.copytree(ROOT / "npm/bin", stage / "npm/bin")
        for path in ("Cargo.toml", "README.md", "npm/package.json"):
            shutil.copyfile(ROOT / path, stage / path)
        (stage / "npm/spikes").mkdir()
        (stage / "npm/spikes/canary").write_text("excluded even below the package root")
        expected = ["package.json", "bin/stack", "bin/install-native.cjs", "README.md", "build-info.json"]
        head = run("git", "rev-parse", "HEAD").strip()
        for platform in ("linux-arm64", "linux-x64", "darwin-arm64", "darwin-x64"):
            binary = f"synthetic {platform}".encode()
            artifact = stage / "artifacts" / platform
            artifact.mkdir(parents=True)
            (artifact / "stack").write_bytes(binary)
            info = dict(version=manifest["version"], commit=head, platform=platform,
                        sha256=hashlib.sha256(binary).hexdigest())
            (artifact / "build-info.json").write_text(json.dumps(info))
            expected.append(f"binaries/{platform}/stack")
        run("node", ROOT / "scripts/package.mjs", cwd=stage)
        report, = json.loads(run("npm", "pack", "./npm", "--offline", "--ignore-scripts", "--json", cwd=stage))
        verify(stage / report["filename"], expected)


if __name__ == "__main__":
    main()
