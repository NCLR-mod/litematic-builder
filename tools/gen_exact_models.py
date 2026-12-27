#!/usr/bin/env python3
"""从原版 1.21.8 资源生成“逐状态精确虚影模型”：
读取 litematic 的 palette 状态（或 tools/ghost_states.txt），通过原版 blockstates + models
解析出真实几何和真实贴图名，生成 assets/litematic_builder/models/ghost/ex_*.json，
并写入 src/ghost_exact.rs（状态字符串 -> 模型键）及同步 src/ghost_models.rs。

用法:
  python3 tools/gen_exact_models.py /path/to/xxx.litematic
  python3 tools/gen_exact_models.py            # 使用 tools/ghost_states.txt
"""
from pathlib import Path
import gzip, hashlib, json, re, struct, subprocess, sys

ROOT = Path(__file__).resolve().parent.parent
GHOST = ROOT / "assets/litematic_builder/models/ghost"
STATES_FILE = ROOT / "tools/ghost_states.txt"
VERSION = "1.21.8"
BASE = f"https://raw.githubusercontent.com/InventivetalentDev/minecraft-assets/{VERSION}/assets/minecraft/"
CACHE = Path("/tmp/vanilla_assets") / VERSION
CACHE.mkdir(parents=True, exist_ok=True)
LOCAL = Path("/tmp/mcassets/minecraft-assets-1.21.8/assets/minecraft")


def fetch(rel: str):
    local = LOCAL / rel
    if local.exists():
        try:
            return json.loads(local.read_text(encoding="utf-8"))
        except Exception:
            pass
    path = CACHE / rel
    if not path.exists():
        path.parent.mkdir(parents=True, exist_ok=True)
        url = BASE + rel
        r = subprocess.run(["curl", "-L", "--max-time", "20", "-s", "-f", "-o", str(path), url])
        if r.returncode != 0:
            if path.exists():
                path.unlink()
            return None
    try:
        return json.loads(path.read_text(encoding="utf-8"))
    except Exception:
        return None


# ── 读取 litematic 的 palette 状态 ───────────────────────────────
def read_states(path: Path):
    f = gzip.open(path, "rb")
    def rs():
        n = struct.unpack(">H", f.read(2))[0]
        return f.read(n).decode("utf-8", "replace")
    def payload(t):
        if t == 1: return f.read(1)[0]
        if t == 2: return struct.unpack(">h", f.read(2))[0]
        if t == 3: return struct.unpack(">i", f.read(4))[0]
        if t == 4: return struct.unpack(">q", f.read(8))[0]
        if t == 5: return struct.unpack(">f", f.read(4))[0]
        if t == 6: return struct.unpack(">d", f.read(8))[0]
        if t == 7:
            n = struct.unpack(">i", f.read(4))[0]
            return f.read(n)
        if t == 8: return rs()
        if t == 9:
            et = f.read(1)[0]
            n = struct.unpack(">i", f.read(4))[0]
            return [payload(et) for _ in range(n)]
        if t == 10:
            d = {}
            while True:
                tt = f.read(1)[0]
                if tt == 0: return d
                k = rs()
                d[k] = payload(tt)
        if t == 11:
            n = struct.unpack(">i", f.read(4))[0]
            return list(struct.unpack(f">{n}i", f.read(4 * n)))
        if t == 12:
            n = struct.unpack(">i", f.read(4))[0]
            return list(struct.unpack(f">{n}q", f.read(8 * n)))
        raise ValueError(t)
    t = f.read(1)[0]
    rs()
    root = payload(t)
    states = set()
    for region in root.get("Regions", {}).values():
        for entry in region.get("BlockStatePalette", []):
            name = entry.get("Name")
            if not name:
                continue
            props = entry.get("Properties") or {}
            if props:
                name += "[" + ",".join(f"{k}={props[k]}" for k in sorted(props)) + "]"
            states.add(name)
    return sorted(states)


def parse_state(state: str):
    if "[" in state:
        name, rest = state.split("[", 1)
        props = {}
        for pair in rest.rstrip("]").split(","):
            if "=" in pair:
                k, v = pair.split("=", 1)
                props[k] = v
        return name.replace("minecraft:", ""), props
    return state.replace("minecraft:", ""), {}


# ── blockstate 选择 ────────────────────────────────────────────
def match_when(when, props):
    if when is None:
        return True
    if isinstance(when, list):  # OR
        return any(match_when(w, props) for w in when)
    for key, want in when.items():
        val = props.get(key)
        if val is None:
            return False
        if str(val) not in str(want).split("|"):
            return False
    return True


def select_parts(blockstate, props):
    if "variants" in blockstate:
        best = None
        best_score = -1
        for key, value in blockstate["variants"].items():
            matched = True
            score = 0
            if key:
                for pair in key.split(","):
                    if "=" not in pair:
                        continue
                    k, v = pair.split("=", 1)
                    if props.get(k) != v:
                        matched = False
                        break
                    score += 1
            if matched and score > best_score:
                best = value
                best_score = score
        if best is None:
            return None
        if isinstance(best, list):
            best = best[0] if best else None
        return [best] if best else None
    if "multipart" in blockstate:
        parts = []
        for case in blockstate["multipart"]:
            if not match_when(case.get("when"), props):
                continue
            apply = case.get("apply")
            if isinstance(apply, list):
                apply = apply[0] if apply else None
            if apply:
                parts.append(apply)
        return parts
    return None


# ── 模型继承解析 ───────────────────────────────────────────────
_model_cache = {}


def resolve_model(model_id: str):
    if model_id in _model_cache:
        return _model_cache[model_id]
    _model_cache[model_id] = None
    mid = model_id.replace("minecraft:", "")
    if mid.startswith("builtin/") or mid.startswith("horizon:"):
        return None
    chain = []
    cur = mid
    seen = set()
    while cur and cur not in seen:
        seen.add(cur)
        if cur.startswith("builtin/"):
            break
        data = fetch(f"models/{cur}.json")
        if data is None:
            break
        chain.append(data)
        parent = data.get("parent")
        if not parent:
            break
        parent = parent.replace("minecraft:", "")
        if parent.startswith("builtin/"):
            break
        cur = parent
    textures = {}
    elements = None
    parents = []
    for data in reversed(chain):  # 从根父模型往子模型覆盖
        if "textures" in data:
            textures.update(data["textures"])
        if "elements" in data:
            elements = data["elements"]
        if data.get("parent"):
            parents.append(data["parent"])

    def resolve_tex(v):
        seen_alias = set()
        while isinstance(v, str) and v.startswith("#"):
            key = v[1:]
            if key in seen_alias or key not in textures:
                return None
            seen_alias.add(key)
            v = textures[key]
        return v

    resolved = {}
    for key, val in textures.items():
        txt = resolve_tex(val)
        if isinstance(txt, str):
            if txt.startswith("minecraft:"):
                resolved[key] = txt
            elif "/" in txt:
                resolved[key] = "minecraft:" + txt
            else:
                resolved[key] = txt
    if elements is not None:
        elements = json.loads(json.dumps(elements))
        for el in elements:
            for face in (el.get("faces") or {}).values():
                ref = face.get("texture", "")
                if ref.startswith("#"):
                    key = ref[1:]
                    concrete = resolve_tex(textures.get(key, ref))
                    if concrete is None:
                        face.pop("texture", None)
                    else:
                        # 保持槽位引用，textures 存解析后的值
                        face["texture"] = "#" + key
                    face["tintindex"] = 0
            # 元素自身旋转不支持嵌套；若存在先保留（多数情况没有）
    result = {"textures": resolved, "elements": elements, "parents": parents}
    _model_cache[model_id] = result
    return result


# ── 旋转烘焙 ───────────────────────────────────────────────────
def rot_y(x, y, z, angle):
    if angle == 90: return 16.0 - z, y, x
    if angle == 180: return 16.0 - x, y, 16.0 - z
    if angle == 270: return z, y, 16.0 - x
    return x, y, z


def rot_x(x, y, z, angle):
    # 原版约定：x=90 时模型北面(front)转到下面（如 observer facing=down 用 x:90），
    # x=270 时转到上面（facing=up 用 x:270）。
    if angle == 90: return x, z, 16.0 - y
    if angle == 180: return x, 16.0 - y, 16.0 - z
    if angle == 270: return x, 16.0 - z, y
    return x, y, z


FACE_Y = {
    90: {"north": "east", "east": "south", "south": "west", "west": "north", "up": "up", "down": "down"},
    180: {"north": "south", "south": "north", "east": "west", "west": "east", "up": "up", "down": "down"},
    270: {"north": "west", "west": "south", "south": "east", "east": "north", "up": "up", "down": "down"},
}
FACE_X = {
    90: {"north": "down", "down": "south", "south": "up", "up": "north", "east": "east", "west": "west"},
    180: {"up": "down", "down": "up", "north": "south", "south": "north", "east": "west", "west": "east"},
    270: {"north": "up", "up": "south", "south": "down", "down": "north", "east": "east", "west": "west"},
}


def bake_rotation(elements, rx, ry):
    rx = int(rx or 0) % 360
    ry = int(ry or 0) % 360
    if rx == 0 and ry == 0:
        return elements
    for el in elements:
        if "rotation" in el:
            # 少见的带自身旋转模型（门等），不去动它
            continue
        a = el.get("from"); b = el.get("to")
        pts = []
        for x in (a[0], b[0]):
            for y in (a[1], b[1]):
                for z in (a[2], b[2]):
                    X, Y, Z = x, y, z
                    if rx: X, Y, Z = rot_x(X, Y, Z, rx)
                    if ry: X, Y, Z = rot_y(X, Y, Z, ry)
                    pts.append((X, Y, Z))
        el["from"] = [min(p[i] for p in pts) for i in range(3)]
        el["to"] = [max(p[i] for p in pts) for i in range(3)]
        faces = el.get("faces") or {}
        if rx:
            faces = {FACE_X[rx].get(k, k): v for k, v in faces.items()}
        if ry:
            faces = {FACE_Y[ry].get(k, k): v for k, v in faces.items()}
        el["faces"] = faces
    return elements


CUTOUT_HINTS = ("leaves", "glass", "pane", "ice", "vine", "ladder", "cobweb", "door",
                "trapdoor", "sign", "banner", "cross", "flower", "tulip", "allium",
                "poppy", "bluet", "lily", "orchid", "dripleaf", "kelp", "coral",
                "sapling", "grass", "fern", "crop", "stem", "pickle", "sugar_cane",
                "hanging_roots", "spore_blossom", "pitcher", "candle", "end_rod")


def build_exact_model(state: str):
    base, props = parse_state(state)
    digest = hashlib.sha1(state.encode()).hexdigest()[:8]
    key = f"ex_{base}_{digest}"
    return build_exact_model_parts(base, props, key)


def build_exact_model_parts(base: str, props: dict, key: str):
    if base in ("air", "cave_air", "void_air", "structure_void"):
        return None
    blockstate = fetch(f"blockstates/{base}.json")
    if blockstate is None:
        return None
    parts = select_parts(blockstate, props)
    if not parts:
        return None
    final_textures = {}
    final_elements = []
    all_parents = []
    for idx, apply in enumerate(parts):
        model_id = apply.get("model")
        if not model_id:
            continue
        res = resolve_model(model_id)
        if not res or not res.get("elements"):
            continue
        all_parents += res["parents"]
        prefix = f"p{idx}_"
        for tex_key, concrete in res["textures"].items():
            final_textures[prefix + tex_key] = concrete
        els = json.loads(json.dumps(res["elements"]))
        for el in els:
            faces = el.get("faces") or {}
            new_faces = {}
            for dname, face in faces.items():
                tex = face.get("texture", "")
                if not tex.startswith("#"):
                    continue
                alias = prefix + tex[1:]
                if alias not in final_textures:
                    continue
                face["texture"] = "#" + alias
                face["tintindex"] = 0
                new_faces[dname] = face
            el["faces"] = new_faces
        bake_rotation(els, apply.get("x"), apply.get("y"))
        final_elements += els
    if not final_elements:
        return None
    # 过滤掉没有任何面的空元素
    final_elements = [el for el in final_elements if el.get("faces")]
    if not final_elements:
        return None
    # 确保有 particle
    if "particle" not in final_textures:
        for tex_key, val in final_textures.items():
            if val.startswith("minecraft:block/"):
                final_textures["particle"] = val
                break
    if not final_textures:
        return None
    model = {"textures": final_textures, "elements": final_elements}
    hint_text = base + " " + " ".join(all_parents)
    if any(h in hint_text for h in CUTOUT_HINTS):
        model["render_type"] = "cutout"
    return key, model


def main():
    if len(sys.argv) > 1:
        states = read_states(Path(sys.argv[1]))
        STATES_FILE.write_text("\n".join(states) + "\n", encoding="utf-8")
    else:
        states = [s for s in STATES_FILE.read_text(encoding="utf-8").splitlines() if s.strip()]

    exact = []
    ok = 0
    failed = []
    for state in states:
        base, _ = parse_state(state)
        if base in ("air", "cave_air", "void_air", "structure_void"):
            continue
        res = build_exact_model(state)
        if not res:
            failed.append(state)
            continue
        key, model = res
        (GHOST / f"{key}.json").write_text(json.dumps(model, separators=(",", ":")), encoding="utf-8")
        exact.append((state, key))
        ok += 1
    exact.sort()
    lines = [
        "// Generated by tools/gen_exact_models.py — 精确状态到原版模型键的映射",
        "pub const GHOST_EXACT: &[(&str, &str)] = &[",
    ]
    for state, key in exact:
        lines.append(f'    ("{state}", "{key}"),')
    lines.append("];")
    (ROOT / "src/ghost_exact.rs").write_text("\n".join(lines) + "\n", encoding="utf-8")

    # 移除不再使用的 ex_ 模型，并同步 GHOST_MODEL_KEYS
    used_ex = {k for _, k in exact}
    for p in GHOST.glob("ex_*.json"):
        if p.stem not in used_ex:
            p.unlink()
    names = sorted(p.stem for p in GHOST.glob("*.json"))
    (ROOT / "src/ghost_models.rs").write_text(
        "// Generated alongside assets/litematic_builder/models/ghost/*.json — keep in sync.\n"
        "pub const GHOST_MODEL_KEYS: &[&str] = &[\n"
        + "".join(f'    "{n}",\n' for n in names)
        + "];\n",
        encoding="utf-8",
    )
    print(f"exact models ok: {ok}, failed: {len(failed)}, total keys: {len(names)}")
    if failed:
        print("FAILED STATES:")
        for s in failed:
            print(" ", s)


if __name__ == "__main__":
    main()