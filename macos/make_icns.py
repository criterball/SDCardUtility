"""Builds macos/AppIcon.icns from the same drawing as the Windows icon (res/make_icon.py).

Each size is rendered separately, then packed with Apple's iconutil. Requires Pillow.
Run:  python3 macos/make_icns.py
"""
import importlib.util, subprocess, tempfile
from pathlib import Path

HERE = Path(__file__).parent
spec = importlib.util.spec_from_file_location("make_icon", HERE.parent / "res" / "make_icon.py")
mi = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mi)

with tempfile.TemporaryDirectory() as tmp:
    iconset = Path(tmp) / "AppIcon.iconset"
    iconset.mkdir()
    for base in (16, 32, 128, 256, 512):
        mi.render(base).save(iconset / f"icon_{base}x{base}.png")
        mi.render(base * 2).save(iconset / f"icon_{base}x{base}@2x.png")
    subprocess.run(["iconutil", "-c", "icns", str(iconset), "-o", str(HERE / "AppIcon.icns")], check=True)
print("wrote", HERE / "AppIcon.icns")
