"""Original 1.21.8 lever and redstone wire model state geometry.
Source: Minecraft blockstates/{lever,redstone_wire}.json and
models/block/{lever,lever_on,redstone_dust_dot,redstone_dust_side,
redstone_dust_side_alt,redstone_dust_up}.json. Texture slots are vanilla.
The lever blockstate rotation is applied as an instance matrix, including
the handle's own rotation. Redstone multipart conditions are exactly the
vanilla OR rule. Thin separated layers avoid the ghost renderer's depth fights.
"""
from pathlib import Path
import itertools,json
ROOT=Path(__file__).resolve().parent.parent
GHOST=ROOT/"assets/litematic_builder/models/ghost"
DIRS=("north","east","south","west")
FACES=("floor","wall","ceiling")
def lever(on):
    def face(uv,texture):return {"uv":uv,"texture":texture,"tintindex":0}
    return {"ambientocclusion":False,"textures":{"particle":"minecraft:block/cobblestone","base":"minecraft:block/cobblestone","lever":"minecraft:block/lever"},
            "elements":[{"from":[5,-0.02,4],"to":[11,2.98,12],"faces":{k:face(uv,"#base")for k,uv in {"down":[5,4,11,12],"up":[5,4,11,12],"north":[5,0,11,3],"south":[5,0,11,3],"west":[4,0,12,3],"east":[4,0,12,3]}.items()}},
                        {"from":[7,1,7],"to":[9,11,9],"rotation":{"origin":[8,1,8],"axis":"x","angle":-45 if on else 45},
                        "faces":{k:face([7,6,9,8]if k=="up"else[7,6,9,16],"#lever")for k in ("up","north","south","west","east")}}]}
def wire(states):
    n,e,s,w=states
    connected=[x!=0 for x in states]
    # Vanilla dot appears when no arms or an orthogonal pair meets.
    dot=not any(connected) or any(connected[i] and connected[(i+1)%4] for i in range(4))
    textures={"particle":"minecraft:block/redstone_dust_dot","dot":"minecraft:block/redstone_dust_dot","line0":"minecraft:block/redstone_dust_line0","line1":"minecraft:block/redstone_dust_line1","overlay":"minecraft:block/redstone_dust_overlay"}
    els=[]
    def add_plane(axis,at,rect,face_a,face_b,uv,uv_back,texture,turn=0):
        # Distinct front/back faces and colored/neutral overlay planes; each
        # part also has its own tiny offset (no coplanar duplicate quads).
        [u0,v0,u1,v1]=rect
        for layer,slot in enumerate([texture,"overlay"]):
            for side,(face,coords) in enumerate([(face_a,uv),(face_b,uv_back)]):
                # Axis 'y' top face toward positive, vertical front side may
                # face either way. All four planes remain in the same block.
                delta=(0.025*layer)+(0.008 if side==0 else -0.008)
                depth=at+delta
                if axis=="y":lo=[u0,depth,v0];hi=[u1,depth,v1]
                elif axis=="z":lo=[u0,v0,depth];hi=[u1,v1,depth]
                else:lo=[depth,v0,u0];hi=[depth,v1,u1]
                f={"uv":coords,"texture":"#"+slot,"shade":False}
                if layer==0:f["tintindex"]=0
                if turn:f["rotation"]=turn
                els.append({"from":lo,"to":hi,"shade":False,"faces":{face:f}})
    if dot:add_plane("y",.30,[0,0,16,16],"up","down",[0,0,16,16],[0,16,16,0],"dot")
    for i,c in enumerate(states):
        if c==0:continue
        rect,uv,uvb,tex,rot=[
          ([0,0,16,8],[0,0,16,8],[0,8,16,0],"line0",0),
          ([8,0,16,16],[0,8,16,16],[0,16,16,8],"line1",270),
          ([0,8,16,16],[0,8,16,16],[0,16,16,8],"line0",0),
          ([0,0,8,16],[0,0,16,8],[0,8,16,0],"line1",270)][i]
        add_plane("y",.36+i*.045,rect,"up","down",uv,uvb,tex,rot)
        if c==2:
            # Exact up-model footprint, normal directed toward the wire's
            # interior with a separate backside and decorative overlay.
            axis,at,front,back = [("z",.31,"south","north"),("x",15.64,"west","east"),("z",15.64,"north","south"),("x",.31,"east","west")][i]
            add_plane(axis,at,[0,0,16,16],front,back,[0,0,16,16],[16,0,0,16],"line0")
    return {"ambientocclusion":False,"render_type":"cutout","textures":textures,"elements":els}
def put(key,model):
    (GHOST/(key+".json")).write_text(json.dumps(model,separators=(",",":"))+"\n",encoding="utf-8",newline="\n")
def main():
    keys=[]
    for face,facing,power in itertools.product(FACES,DIRS,(0,1)):
        key=f"leverstate_{face}_{facing}_{power}";put(key,lever(power));keys.append(key)
    for states in itertools.product(range(3),repeat=4):
        key="wirestate_"+''.join(map(str,states));put(key,wire(states));keys.append(key)
    put("base_lever",lever(False));put("base_redstone_wire",wire((0,0,0,0)))
    p=ROOT/"src/ghost_models.rs";s=p.read_text(encoding="utf-8")
    for line in s.splitlines():
        if line.startswith(('    "leverstate_','    "wirestate_')):s=s.replace(line+"\n","")
    i=s.index('    "');s=s[:i]+''.join(f'    "{key}",\n'for key in sorted(keys))+s[i:];p.write_text(s,encoding="utf-8",newline="\n")
    print("lever and wire models",len(keys))
if __name__=="__main__":main()