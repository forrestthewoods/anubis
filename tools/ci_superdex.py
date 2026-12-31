"""Build SuperDex wheels or run its native tests, from the fork's checkout."""

import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import xml.etree.ElementTree as ET


CORE = ["physics", "robotics"]
ALL = CORE + [
    "physics_fp64", "robotics_fp64", "recorder", "recorder_fp64",
    "lab", "physics_debugger", "studio", "mesh_cli",
]
SUITES = [
    "//superdex_physics/libraries/mochi/mochi_core:mochi_core_test",
    "//superdex_physics/libraries/mochi/mochi_physics:mochi_physics_test",
    "//superdex_physics/libraries/mochi/mochi_physics:mochi_physics_differentiable_test",
    "//superdex_robotics:superdex_robotics_test",
    "//superdex_lab:superdex_lab_test",
] + [
    f"//superdex_recorder:superdex_recorder_{name}_test"
    for name in (
        "core", "physics", "restorer", "frame_bank", "frames", "reader",
        "robotics", "frame_bank_recording", "render_models",
    )
]
# Guard against passing an empty filter or disabling the regressions (#337).
REGRESSIONS = {
    "Vec2d.RcpSqrtApprox", "Vec4r.RcpSqrtApprox", "Vec8r.RcpSqrtApprox",
    "Vec16r.RcpSqrtApprox", "Vec2d.Ln",
    "SimdStaticCast.FloatingSpecialValuesAndSafeIntegerBoundaries",
}


def build(platform, targets):
    """Use the reported outputs so a stale file can't satisfy a check."""
    exe = "anubis.exe" if os.name == "nt" else "anubis"
    manifest = Path("../outputs.json")
    subprocess.run([
        Path("../anubis/target/release") / exe, "build", "--no-tui", "--stats",
        "--outputs-json", manifest, "-m", f"//mode:{platform}_release", "-t", *targets,
    ], check=True)
    outputs = json.loads(manifest.read_text(encoding="utf-8"))
    files = {item["target"]: Path(item["files"][0]) for item in outputs}
    if files.keys() != set(targets):
        raise RuntimeError(f"Unexpected targets in {manifest}: {files.keys()}")
    return files


def wheels(platform, selection):
    packages = ALL if selection == "all" else CORE
    files = build(platform, [f"//:{name}_wheel" for name in packages])
    dest = Path("../dist")
    dest.mkdir()
    tag = {"linux": "manylinux_2_28_x86_64", "win": "win_amd64"}[platform]
    for name in packages:
        path = files[f"//:{name}_wheel"]
        if not path.match(f"superdex_{name}-*-cp312-cp312-{tag}.whl"):
            raise RuntimeError(f"Unexpected {name} wheel: {path}")
        print(path.name)
        shutil.copyfile(path, dest / path.name)


def check_suite(name, binary, reports):
    # Core and Physics ship their own assets. Lab and Robotics use root assets.
    assets = "superdex_physics/assets" if name.startswith("mochi_") else "assets"
    env = dict(os.environ, MOCHI_ASSETS_PATH=Path(assets).resolve().as_posix() + "/")
    fixture = Path("superdex_recorder/test/fixtures/previous_rerun_episode.rrd")
    env["SUPERDEX_PREVIOUS_RERUN_EPISODE"] = fixture.resolve().as_posix()
    xml = reports / f"{name}.xml"
    with (reports / f"{name}.log").open("wb") as log:
        subprocess.run([binary, f"--gtest_output=xml:{xml.as_posix()}"], env=env,
                       stdout=log, stderr=subprocess.STDOUT, timeout=1200, check=True)

    passed = {
        f"{case.get('classname')}.{case.get('name')}"
        for case in ET.parse(xml).iter("testcase")
        if case.get("status") == "run" and case.get("result") == "completed"
        and case.find("failure") is None and case.find("error") is None
    }
    if not passed:
        raise RuntimeError(f"{name} passed no tests")
    print(name, len(passed), "passed")
    if name == "mochi_core_test":
        if REGRESSIONS - passed:
            raise RuntimeError(f"Missing regression coverage: {REGRESSIONS - passed}")
        print("Verified", sorted(REGRESSIONS))
        if sys.platform == "linux":
            # The Linux compiler runtime must leave system math to libm.
            symbols = subprocess.check_output(["readelf", "--wide", "--dyn-syms", binary], text=True)
            for function in ("sqrt", "log"):
                if f" UND {function}@GLIBC_" not in symbols:
                    raise RuntimeError(f"Missing versioned {function} import")


def native():
    reports = Path("../reports")
    reports.mkdir()
    files = build("win" if os.name == "nt" else "linux", SUITES)
    failures = []
    for target, binary in files.items():
        name = target.split(":")[-1]
        try:
            check_suite(name, binary, reports)
        except (OSError, RuntimeError, subprocess.SubprocessError, ET.ParseError) as error:
            print(f"::error::{name}: {error}")
            failures.append(name)
    if failures:
        sys.exit(f"Check the native reports for {failures}")


if __name__ == "__main__":
    if sys.argv[1] == "native":
        native()
    else:
        wheels(sys.argv[1], sys.argv[2])
