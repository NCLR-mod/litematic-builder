#!/usr/bin/env python3
"""给引用了带透明像素贴图的模型补上 "render_type":"cutout"。
引擎的 draw_model_instances 会拒绝 translucent 槽位的模型；显式 cutout 可以避免整批模型被丢弃。
"""
from pathlib import Path
import json, subprocess
from PIL import Image

ROOT = Path(__file__).resolve().parent.parent
GHOST = ROOT / "assets/litematic_builder/models/ghost"
TEXCACHE = Path("/tmp/texcache")
TEXCACHE.mkdir(parents=True, exist_ok=True)
BASE = "https://raw.githubusercontent.com/InventivetalentDev/minecraft-assets/1.21.8/assets/minecraft/textures/block/"


def texture_transparent(name: str):
    path = TEXCACHE / f"{name}.png"
    if not path.exists() or path.stat().st_size == 0:
        subprocess.run(["curl", "-L", "--max-time", "15", "-s", "-f", "-o", str(path), BASE + name + ".png"])
    if not path.exists() or path.stat().st_size == 0:
        return None
    try:
        im = Image.open(path).convert("RGBA")
        return im.getchannel("A").getextrema()[0] < 255
    except Exception:
        return None


def main():
    cache = {}
    missing = set()
    changed = 0
    for f in sorted(GHOST.glob("*.json")):
        model = json.loads(f.read_text(encoding="utf-8"))
        needs = False
        for val in (model.get("textures") or {}).values():
            if isinstance(val, str) and val.startswith("minecraft:block/"):
                name = val[len("minecraft:block/"):]
                if name not in cache:
                    cache[name] = texture_transparent(name)
                if cache[name] is None:
                    missing.add(name)
                elif cache[name]:
                    needs = True
        if needs and model.get("render_type") != "cutout":
            model["render_type"] = "cutout"
            f.write_text(json.dumps(model, separators=(",", ":")), encoding="utf-8")
            changed += 1
    print("cutout added:", changed, "missing textures:", sorted(missing))


if __name__ == "__main__":
    main()