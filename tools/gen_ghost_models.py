#!/usr/bin/env python3
"""生成原版贴图虚影模型（全方块 + 楼梯/台阶/墙/栅栏/活板门/玻璃板/地毯等）。
用法: python3 tools/gen_ghost_models.py
输出: assets/litematic_builder/models/ghost/*.json 与 src/ghost_models.rs
"""
from pathlib import Path
import json

ROOT = Path(__file__).resolve().parent.parent
GHOST = ROOT / "assets/litematic_builder/models/ghost"
GHOST.mkdir(parents=True, exist_ok=True)

FACES = ("down", "up", "north", "south", "west", "east")


def tex(name):
    return f"minecraft:block/{name}"


def make_model(elements, textures, cutout=False):
    model = {"textures": textures, "elements": elements}
    if cutout:
        model["render_type"] = "cutout"
    return model


def face_map(default="#side", up=None, down=None, north=None, south=None, west=None, east=None):
    m = {}
    for f in FACES:
        slot = default
        if f == "up" and up: slot = up
        if f == "down" and down: slot = down
        if f == "north" and north: slot = north
        if f == "south" and south: slot = south
        if f == "west" and west: slot = west
        if f == "east" and east: slot = east
        m[f] = {"texture": slot, "tintindex": 0}
    return m


def box(frm, to, face=None):
    return {"from": list(frm), "to": list(to), "faces": face or face_map()}


def write(name, model):
    (GHOST / f"{name}.json").write_text(json.dumps(model, separators=(",", ":")), encoding="utf-8")


def single_tex(texture):
    return {"particle": tex(texture), "side": tex(texture)}


def mat_tex(stem):
    woods = {"oak", "birch", "spruce", "jungle", "mangrove", "pale_oak", "cherry",
             "acacia", "dark_oak", "crimson", "warped", "bamboo"}
    if stem in woods:
        return f"{stem}_planks"
    special = {
        "stone_brick": "stone_bricks",
        "brick": "bricks",
        "smooth_sandstone": "sandstone_top",
        "smooth_red_sandstone": "red_sandstone_top",
        "deepslate_brick": "deepslate_bricks",
        "deepslate_tile": "deepslate_tiles",
        "polished_blackstone_brick": "polished_blackstone_bricks",
        "mud_brick": "mud_bricks",
        "tuff_brick": "tuff_bricks",
        "end_stone_brick": "end_stone_bricks",
        "quartz": "quartz_block_side",
        "smooth_quartz": "quartz_block_bottom",
        "cobblestone": "cobblestone",
    }
    return special.get(stem, stem)


# 1. 草方块：顶面草、侧面草、底面泥土
write("grass_block", make_model(
    [box((0, 0, 0), (16, 16, 16), face_map(up="#top", down="#bottom"))],
    {"particle": tex("grass_block_side"), "side": tex("grass_block_side"),
     "top": tex("grass_block_top"), "bottom": tex("dirt")},
))

# 2. 额外完整方块
extra_cubes = {
    "moss_block": ("moss_block", None, None),
    "dirt_path": ("dirt", "dirt_path_top", "dirt"),
    "barrel": ("barrel_side", "barrel_top", "barrel_bottom"),
    "beehive": ("beehive_side", "beehive_end", "beehive_side"),
    "dried_kelp_block": ("dried_kelp_side", "dried_kelp_top", "dried_kelp_bottom"),
    "ochre_froglight": ("ochre_froglight_side", "ochre_froglight_top", None),
    "verdant_froglight": ("verdant_froglight_side", "verdant_froglight_top", None),
    "pearlescent_froglight": ("pearlescent_froglight_side", "pearlescent_froglight_top", None),
    "furnace": ("furnace_side", "furnace_top", "furnace_top"),
    "blast_furnace": ("blast_furnace_side", "blast_furnace_top", "blast_furnace_top"),
    "smoker": ("smoker_side", "smoker_top", "smoker_top"),
    "loom": ("loom_side", "loom_top", "loom_top"),
    "smithing_table": ("smithing_table_side", "smithing_table_top", "smithing_table_top"),
    "mushroom_stem": ("mushroom_stem", None, None),
    "crimson_planks": ("crimson_planks", None, None),
    "warped_planks": ("warped_planks", None, None),
}
for name, (side, top, bottom) in extra_cubes.items():
    textures = {"particle": tex(side), "side": tex(side)}
    if top:
        textures["top"] = tex(top)
    if bottom:
        textures["bottom"] = tex(bottom)
    write(name, make_model(
        [box((0, 0, 0), (16, 16, 16), face_map(up="#top" if top else "#side",
                                               down="#bottom" if bottom else "#side"))],
        textures,
    ))

# 3. 楼梯 / 台阶 / 栅栏 / 栅栏门 / 活板门
stems = [
    "oak", "birch", "spruce", "jungle", "mangrove", "pale_oak", "cherry", "acacia",
    "dark_oak", "crimson", "warped", "bamboo",
    "stone", "stone_brick", "brick", "sandstone", "smooth_sandstone", "quartz",
    "polished_diorite", "polished_granite", "diorite", "granite", "andesite",
    "cobblestone", "mossy_cobblestone", "deepslate_brick", "deepslate_tile",
    "blackstone", "polished_blackstone", "polished_blackstone_brick", "smooth_quartz",
]

FACING_HALF = {
    "north": (0, 8, 0, 16, 8, 8),
    "south": (0, 8, 8, 16, 8, 8),
    "west": (0, 8, 0, 8, 8, 16),
    "east": (8, 8, 0, 8, 8, 16),
}

WOODS = {"oak", "birch", "spruce", "jungle", "mangrove", "pale_oak", "cherry", "acacia",
         "dark_oak", "crimson", "warped", "bamboo"}
for stem in stems:
    t = mat_tex(stem)
    # slab
    for kind, (y0, y1) in (("bottom", (0, 8)), ("top", (8, 16)), ("double", (0, 16))):
        write(f"{stem}_slab_{kind}", make_model(
            [box((0, y0, 0), (16, y1, 16))], single_tex(t)))
    # stairs（忽略 shape 弯角，直楼梯形状）
    for facing in ("north", "south", "west", "east"):
        if facing == "north": upper = (5, 8, 0, 11, 8, 8)
        elif facing == "south": upper = (5, 8, 8, 11, 8, 8)
        elif facing == "west": upper = (0, 8, 5, 8, 8, 11)
        else: upper = (8, 8, 5, 8, 8, 11)
        # bottom: full lower slab + upper half toward facing
        x, y, z, w, h, d = upper
        write(f"{stem}_stairs_{facing}_bottom", make_model(
            [box((0, 0, 0), (16, 8, 16)), box((x, y, z), (x + w, y + h, z + d))], single_tex(t)))
        write(f"{stem}_stairs_{facing}_top", make_model(
            [box((0, 8, 0), (16, 16, 16)), box((x, y - 8, z), (x + w, y - 8 + h, z + d))], single_tex(t)))
    # trapdoor（只有木质方块有活板门贴图）
    if stem in WOODS:
        trap_tex = f"{stem}_trapdoor"
        for half in ("top", "bottom"):
            y0, y1 = (13, 16) if half == "top" else (0, 3)
            write(f"{stem}_trapdoor_closed_{half}", make_model(
                [box((0, y0, 0), (16, y1, 16))], single_tex(trap_tex), cutout=True))
        for facing in ("north", "south", "west", "east"):
            if facing == "north": fr, to = (0, 0, 0), (16, 16, 3)
            elif facing == "south": fr, to = (0, 0, 13), (16, 16, 16)
            elif facing == "west": fr, to = (0, 0, 0), (3, 16, 16)
            else: fr, to = (13, 0, 0), (16, 16, 16)
            write(f"{stem}_trapdoor_open_{facing}", make_model(
                [box(fr, to)], single_tex(trap_tex), cutout=True))
    # fence
    for mask in range(16):
        els = [box((6, 0, 6), (10, 16, 10))]
        if mask & 1:  # north
            els += [box((7, 6, 0), (9, 9, 6)), box((7, 12, 0), (9, 15, 6))]
        if mask & 2:  # east
            els += [box((10, 6, 7), (16, 9, 9)), box((10, 12, 7), (16, 15, 9))]
        if mask & 4:  # south
            els += [box((7, 6, 10), (9, 9, 16)), box((7, 12, 10), (9, 15, 16))]
        if mask & 8:  # west
            els += [box((0, 6, 7), (6, 9, 9)), box((0, 12, 7), (6, 15, 9))]
        write(f"{stem}_fence_c{mask}", make_model(els, single_tex(t)))
    # fence gate（简化成关着的门，不分朝向）
    gate_els = [
        box((1, 0, 6), (4, 16, 10)),
        box((12, 0, 6), (15, 16, 10)),
        box((4, 5, 7), (12, 9, 9)),
        box((4, 11, 7), (12, 15, 9)),
    ]
    write(f"{stem}_fence_gate", make_model(gate_els, single_tex(t)))

# 4. 墙：按 up + 四个方向（none/low/tall）生成全部组合
wall_stems = ["sandstone", "brick", "diorite", "granite", "andesite", "stone_brick",
              "cobblestone", "mossy_cobblestone", "polished_blackstone", "blackstone"]
DIRS = ("north", "south", "east", "west")
# 方向编码：0 none, 1 low, 2 tall
for stem in wall_stems:
    t = mat_tex(stem)
    for up in (0, 1):
        for code in range(81):
            vals = []
            n = code
            for _ in range(4):
                vals.append(n % 3)
                n //= 3
            north, south, east, west = vals
            els = []
            post_h = 16 if up else 14
            els.append(box((4, 0, 4), (12, post_h, 12)))
            def arm(direction, level):
                if level == 0:
                    return None
                h = 14 if level == 2 else 8
                if direction == "north": return box((5, 0, 0), (11, h, 5))
                if direction == "south": return box((5, 0, 11), (11, h, 16))
                if direction == "west": return box((0, 0, 5), (5, h, 11))
                return box((11, 0, 5), (16, h, 11))
            for d, lv in (("north", north), ("south", south), ("east", east), ("west", west)):
                a = arm(d, lv)
                if a: els.append(a)
            write(f"{stem}_wall_w{up}{north}{south}{east}{west}", make_model(els, single_tex(t)))

# 5. 玻璃板 / 铁栏杆（十字薄板）
for color in ["white", "orange", "magenta", "light_blue", "yellow", "lime", "pink", "gray",
              "light_gray", "cyan", "purple", "blue", "brown", "green", "red", "black"]:
    t = f"{color}_stained_glass"
    write(f"{t}_pane", make_model(
        [box((7, 0, 0), (9, 16, 16)), box((0, 0, 7), (16, 16, 9))],
        single_tex(t), cutout=True))
write("glass_pane", make_model(
    [box((7, 0, 0), (9, 16, 16)), box((0, 0, 7), (16, 16, 9))], single_tex("glass"), cutout=True))
write("iron_bars", make_model(
    [box((7, 0, 0), (9, 16, 16)), box((0, 0, 7), (16, 16, 9))], single_tex("iron_bars"), cutout=True))

# 6. 地毯
for color in ["white", "orange", "magenta", "light_blue", "yellow", "lime", "pink", "gray",
              "light_gray", "cyan", "purple", "blue", "brown", "green", "red", "black"]:
    write(f"{color}_carpet", make_model(
        [box((0, 0, 0), (16, 1, 16))], single_tex(f"{color}_wool")))

# 同步 GHOST_MODEL_KEYS
names = sorted(p.stem for p in GHOST.glob("*.json"))
(ROOT / "src/ghost_models.rs").write_text(
    "// Generated alongside assets/litematic_builder/models/ghost/*.json — keep in sync.\n"
    "pub const GHOST_MODEL_KEYS: &[&str] = &[\n"
    + "".join(f'    "{n}",\n' for n in names)
    + "];\n",
    encoding="utf-8",
)
print("models:", len(names))

# 7. 修正贴图：部分方块原版贴图不是与方块同名的单张图
def replace_cube(name, side, top=None, bottom=None, cutout=False):
    textures = {"particle": tex(side), "side": tex(side)}
    if top: textures["top"] = tex(top)
    if bottom: textures["bottom"] = tex(bottom)
    write(name, make_model(
        [box((0, 0, 0), (16, 16, 16), face_map(
            up="#top" if top else "#side",
            down="#bottom" if bottom else "#side",
        ))],
        textures,
        cutout=cutout,
    ))

replace_cube("quartz_block", "quartz_block_side", "quartz_block_top", "quartz_block_bottom")
replace_cube("smooth_quartz", "quartz_block_bottom", "quartz_block_bottom", "quartz_block_bottom")
replace_cube("chiseled_quartz_block", "chiseled_quartz_block", "chiseled_quartz_block_top", "chiseled_quartz_block_top")
replace_cube("magma_block", "magma")
replace_cube("target_block", "target_side", "target_top", "target_top")
replace_cube("basalt", "basalt_side", "basalt_top", "basalt_top")
replace_cube("polished_basalt", "polished_basalt_side", "polished_basalt_top", "polished_basalt_top")
replace_cube("bookshelf", "bookshelf", "oak_planks", "oak_planks")
replace_cube("ice", "ice", cutout=True)
replace_cube("packed_ice", "packed_ice", cutout=True)
replace_cube("blue_ice", "blue_ice", cutout=True)
replace_cube("tinted_glass", "tinted_glass", cutout=True)
replace_cube("smooth_sandstone", "sandstone_top")
replace_cube("smooth_red_sandstone", "red_sandstone_top")
replace_cube("snow_block", "snow")

# 重新同步（上面修正后无需新增文件，但保持顺序一致）
names = sorted(p.stem for p in GHOST.glob("*.json"))
(ROOT / "src/ghost_models.rs").write_text(
    "// Generated alongside assets/litematic_builder/models/ghost/*.json — keep in sync.\npub const GHOST_MODEL_KEYS: &[&str] = &[\n"
    + "".join(f'    "{n}",\n' for n in names)
    + "];\n",
    encoding="utf-8",
)
print("final models:", len(names))


# 8. 方块实体渲染的方块：用原版贴图做近似形状（招牌/旗帜/床/锁链/避雷针等）
wood_list = ["oak", "birch", "spruce", "jungle", "mangrove", "pale_oak", "cherry", "acacia", "dark_oak", "crimson", "warped", "bamboo"]
for wood in wood_list:
    t = f"{wood}_planks"
    for facing in ("north", "south", "west", "east"):
        if facing == "north": frm, to = (1, 4, 0), (15, 13, 2)
        elif facing == "south": frm, to = (1, 4, 14), (15, 13, 16)
        elif facing == "west": frm, to = (0, 4, 1), (2, 13, 15)
        else: frm, to = (14, 4, 1), (16, 13, 15)
        write(f"sign_{wood}_{facing}", make_model([box(frm, to)], single_tex(t)))
        # 墙上悬挂牌
        if facing == "north": frm, to = (1, 5, 0), (15, 11, 2)
        elif facing == "south": frm, to = (1, 5, 14), (15, 11, 16)
        elif facing == "west": frm, to = (0, 5, 1), (2, 11, 15)
        else: frm, to = (14, 5, 1), (16, 11, 15)
        write(f"hsign_{wood}_{facing}", make_model([box(frm, to)], single_tex(t)))
    write(f"sign_{wood}_post", make_model([
        box((7, 0, 7), (9, 9, 9)),
        box((1, 8, 6.5), (15, 15, 9.5)),
    ], single_tex(t)))
    write(f"hsign_{wood}_top", make_model([
        box((7, 10, 7), (9, 16, 9)),
        box((1, 4, 6.5), (15, 11, 9.5)),
    ], single_tex(t)))

for color in ["white", "orange", "magenta", "light_blue", "yellow", "lime", "pink", "gray",
              "light_gray", "cyan", "purple", "blue", "brown", "green", "red", "black"]:
    t = f"{color}_wool"
    for facing in ("north", "south", "west", "east"):
        if facing == "north": frm, to = (2, 2, 0), (14, 16, 1)
        elif facing == "south": frm, to = (2, 2, 15), (14, 16, 16)
        elif facing == "west": frm, to = (0, 2, 2), (1, 16, 14)
        else: frm, to = (15, 2, 2), (16, 16, 14)
        write(f"banner_{color}_{facing}", make_model([box(frm, to)], single_tex(t)))
    write(f"banner_{color}_post", make_model([
        box((7, 0, 7), (9, 16, 9)),
        box((2, 2, 8), (14, 16, 8.6)),
    ], single_tex(t)))
    write(f"bed_{color}", make_model([
        box((0, 0, 0), (16, 9, 16)),
    ], single_tex(t)))
    # 地毯/床通用贴图已存在；毛线色直接用于床面

write("chain_y", make_model([box((6.5, 0, 6.5), (9.5, 16, 9.5))], single_tex("chain"), cutout=True))
write("lightning_rod_y", make_model([box((6, 0, 6), (10, 16, 10)), box((7, 0, 7), (9, 2, 9))], single_tex("lightning_rod"), cutout=True))
write("chest_like", make_model([box((1, 0, 1), (15, 14, 15))], single_tex("oak_planks")))
write("pot_like", make_model([box((4, 0, 4), (12, 14, 12))], single_tex("bricks")))
write("copper_statue", make_model([box((4, 0, 4), (12, 14, 12))], single_tex("oxidized_copper")))

names = sorted(p.stem for p in GHOST.glob("*.json"))
(ROOT / "src/ghost_models.rs").write_text(
    "// Generated alongside assets/litematic_builder/models/ghost/*.json — keep in sync.\npub const GHOST_MODEL_KEYS: &[&str] = &[\n"
    + "".join(f'    "{n}",\n' for n in names)
    + "];\n",
    encoding="utf-8",
)
print("with decorations:", len(names))
