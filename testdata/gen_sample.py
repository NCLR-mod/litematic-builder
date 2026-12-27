import gzip, struct, sys

def tag(id_, name, payload):
    nb = name.encode()
    return bytes([id_]) + struct.pack('>H', len(nb)) + nb + payload

def t_str(name, v):
    b = v.encode()
    return tag(8, name, struct.pack('>H', len(b)) + b)

def t_int(name, v):
    return tag(3, name, struct.pack('>i', v))

def t_comp(name, inner):
    return tag(10, name, inner + b'\x00')

def t_list_comp(name, items):
    body = b''.join(items)
    return tag(9, name, bytes([10]) + struct.pack('>i', len(items)) + body)

def t_longarray(name, longs):
    body = b''.join(struct.pack('>q', v) for v in longs)
    return tag(12, name, struct.pack('>i', len(longs)) + body)

sx, sy, sz = 3, 2, 3
# palette: 0=air 1=stone 2=oak_planks
palette = [('minecraft:air', {}), ('minecraft:stone', {}),
           ('minecraft:oak_planks', {'axis': 'y'})]

bits = 2
per_long = 64 // bits
total = sx * sy * sz
longs = [0] * ((total + per_long - 1) // per_long)

def set_idx(x, y, z, v):
    i = x + z * sx + y * sx * sz
    li, off = divmod(i, per_long)
    longs[li] |= (v & ((1 << bits) - 1)) << (off * bits)

for z in range(sz):
    for x in range(sx):
        set_idx(x, 0, z, 1)
set_idx(1, 1, 1, 2)

pal_items = []
for name, props in palette:
    inner = t_str('Name', name)
    if props:
        inner += t_comp('Properties', b''.join(t_str(k, v) for k, v in props.items()))
    pal_items.append(inner + b'\x00')

region = (
    t_comp('Position', t_int('x', 0) + t_int('y', 0) + t_int('z', 0))
    + t_comp('Size', t_int('x', sx) + t_int('y', sy) + t_int('z', sz))
    + t_list_comp('BlockStatePalette', pal_items)
    + t_longarray('BlockStates', longs)
    + t_list_comp('Entities', [])
    + t_list_comp('TileEntities', [])
)

root = (
    t_int('MinecraftDataVersion', 3953)
    + t_int('Version', 6)
    + t_int('SubVersion', 1)
    + t_comp('Metadata', t_str('Name', 'sample'))
    + t_comp('Regions', t_comp('main', region))
)

data = b'\x0a' + struct.pack('>H', 0) + root + b'\x00'
open('/tmp/lbtest/sample.litematic', 'wb').write(gzip.compress(data))
print('wrote', len(data), 'bytes nbt')
