"""Produce rail-state ghost models with the game's original texture slots.
Geometry uses the vanilla rail_flat/rail_curved footprint (y=1/16).
The instance transform in client.rs implements exact slopes and blockstate yaw.
Two non-coplanar sides avoid translucent depth fighting.
Reference: Minecraft 1.21.8 blockstates/{rail,powered_rail,detector_rail,activator_rail}.json.
"""
import json
from pathlib import Path
ROOT=Path(__file__).resolve().parent.parent
GHOST=ROOT/"assets/litematic_builder/models/ghost"
BASES=("rail","powered_rail","detector_rail","activator_rail")
STRAIGHT=("north_south","east_west","ascending_north","ascending_east","ascending_south","ascending_west")
CURVES=("south_east","south_west","north_west","north_east")
def make(texture):
    return {"ambientocclusion":False,"render_type":"cutout","textures":{"rail":f"minecraft:block/{texture}","particle":f"minecraft:block/{texture}"},
            "elements":[{"from":[0,1,0],"to":[16,1,16],"shade":False,"faces":{"up":{"uv":[0,0,16,16],"texture":"#rail","tintindex":0}}},
                        {"from":[0,0.8,0],"to":[16,0.8,16],"shade":False,"faces":{"down":{"uv":[0,16,16,0],"texture":"#rail","tintindex":0}}}]}
def main():
    keys=[]
    for base in BASES:
        for power in ([False] if base=="rail" else [False,True]):
            for shape in STRAIGHT+(CURVES if base=="rail" else ()):
                key=f"railstate_{base}_{int(power)}_{shape}"
                tex="rail_corner" if shape in CURVES else base+("_on" if power else "")
                (GHOST/(key+".json")).write_text(json.dumps(make(tex),separators=(",",":"))+"\n",encoding="utf-8",newline="\n")
                keys.append(key)
        # Even legacy base lookup must not give an ascending rail for a flat state.
        (GHOST/f"base_{base}.json").write_text(json.dumps(make(base),separators=(",",":"))+"\n",encoding="utf-8",newline="\n")
    p=ROOT/"src/ghost_models.rs"
    s=p.read_text(encoding="utf-8");i=s.index("    \"")
    old=[line for line in s.splitlines() if line.startswith('    "railstate_')]
    for line in old:s=s.replace(line+"\n","")
    i=s.index("    \"")
    s=s[:i]+''.join(f'    "{key}",\n' for key in sorted(keys))+s[i:]
    p.write_text(s,encoding="utf-8",newline="\n")
    print("rail state models",len(keys))
if __name__=="__main__":main()