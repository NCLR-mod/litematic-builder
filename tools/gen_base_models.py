#!/usr/bin/env python3
"""用本地解压的 1.21.8 原版资源，为全部方块生成“通用基础模型”(base_<block>)，
并为带 facing / axis 属性的功能方块生成常用朝向变体。这样任何投影里的漏斗、活塞、
发射器、投掷器、侦测器、熔炉等都不会再回退成纯色方块。

依赖 /tmp/mcassets/minecraft-assets-1.21.8/assets/minecraft 目录（见会话记录解压命令）。
"""
from pathlib import Path
import json, re
import gen_exact_models as ex

ROOT = Path(__file__).resolve().parent.parent
GHOST = ROOT / "assets/litematic_builder/models/ghost"
BLOCKSTATES = Path("/tmp/mcassets/minecraft-assets-1.21.8/assets/minecraft/blockstates")

# 这些方块用专门的形状族/精确状态处理，不重复生成 base_
SKIP_PREFIX = (
    "oak_stairs", "birch_stairs", "spruce_stairs", "jungle_stairs", "acacia_stairs",
    "dark_oak_stairs", "mangrove_stairs", "cherry_stairs", "pale_oak_stairs",
    "crimson_stairs", "warped_stairs", "bamboo_stairs", "stone_stairs",
    "stone_brick_stairs", "brick_stairs", "sandstone_stairs", "smooth_sandstone_stairs",
    "red_sandstone_stairs", "smooth_red_sandstone_stairs", "quartz_stairs",
)
FACING_SKIP_SUFFIX = ("_stairs", "_door", "_trapdoor", "_fence", "_fence_gate",
                      "_wall", "_sign", "_hanging_sign", "_wall_sign", "_banner", "_bed")


def parse_variant_key(key: str):
    props = {}
    if not key:
        return props
    for pair in key.split(","):
        if "=" in pair:
            k, v = pair.split("=", 1)
            props[k] = v
    return props


def multipart_default_props(bs):
    # 第一轮：空属性；如果匹配不到，再用每个条件里最常见的值组合
    first = ex.select_parts(bs, {})
    if first:
        return {}
    props = {}
    values = {}
    for case in bs.get("multipart", []):
        when = case.get("when")
        if not isinstance(when, dict):
            continue
        for k, v in when.items():
            for opt in str(v).split("|"):
                values.setdefault(k, []).append(opt)
    for k, vals in values.items():
        if k in ("north", "south", "east", "west", "up", "down"):
            if "true" in vals:
                props[k] = "true"
            elif "side" in vals:
                props[k] = "side"
            elif "tall" in vals:
                props[k] = "tall"
            elif "low" in vals:
                props[k] = "low"
        else:
            props[k] = vals[0]
    return props


def main():
    written = set()
    ok = 0
    failed = []
    for f in sorted(BLOCKSTATES.glob("*.json")):
        base = f.stem
        if base in ("air", "cave_air", "void_air", "structure_void"):
            continue
        try:
            bs = json.loads(f.read_text(encoding="utf-8"))
        except Exception:
            continue
        candidates = []  # (key, props)

        if "variants" in bs and bs["variants"]:
            variants = list(bs["variants"].items())
            first_key = variants[0][0]
            default_props = parse_variant_key(first_key)
            candidates.append((f"base_{base}", default_props))

            # facing 变体（排除已经有专用形状的方块）
            is_special = base.endswith(FACING_SKIP_SUFFIX) or base in SKIP_PREFIX
            if not is_special:
                seen_facing = {}
                for vkey in bs["variants"]:
                    props = parse_variant_key(vkey)
                    facing = props.get("facing")
                    if facing and facing not in seen_facing:
                        seen_facing[facing] = props
                if default_props.get("facing"):
                    seen_facing.setdefault(default_props["facing"], default_props)
                for facing, props in seen_facing.items():
                    candidates.append((f"base_{base}_f_{facing}", props))

                seen_axis = {}
                for vkey in bs["variants"]:
                    props = parse_variant_key(vkey)
                    axis = props.get("axis")
                    if axis and axis not in seen_axis:
                        seen_axis[axis] = props
                for axis, props in seen_axis.items():
                    candidates.append((f"base_{base}_a_{axis}", props))
        elif "multipart" in bs:
            props = multipart_default_props(bs)
            candidates.append((f"base_{base}", props))
        else:
            continue

        for key, props in candidates:
            if key in written:
                continue
            res = ex.build_exact_model_parts(base, props, key)
            if not res:
                if key == f"base_{base}":
                    failed.append(base)
                continue
            out_key, model = res
            (GHOST / f"{out_key}.json").write_text(json.dumps(model, separators=(",", ":")), encoding="utf-8")
            written.add(out_key)
            if key == f"base_{base}":
                ok += 1

    # 清理不再使用的 base_ 模型
    for p in GHOST.glob("base_*.json"):
        if p.stem not in written:
            p.unlink()

    names = sorted(p.stem for p in GHOST.glob("*.json"))
    (ROOT / "src/ghost_models.rs").write_text(
        "// Generated alongside assets/litematic_builder/models/ghost/*.json — keep in sync.\n"
        "pub const GHOST_MODEL_KEYS: &[&str] = &[\n"
        + "".join(f'    "{n}",\n' for n in names)
        + "];\n",
        encoding="utf-8",
    )
    print(f"base models ok: {ok}, total base keys: {len(written)}, all keys: {len(names)}, failed blocks: {len(failed)}")
    print("failed sample:", failed[:40])


if __name__ == "__main__":
    main()