"""The social lobby's loose objects' own collision shapes, for the server's
physics (`props.rs`).

    python tools/gen_prop_shapes.py <echo _data/5932408047/rad15/win10> [<christmas map package>]

An object's shape is the `CPhysicsResource` named by its model with a
14-character suffix, as a CSymbol64 (all ten of the christmas lobby's agree
on `SUFFIX`). Which object has which model: the level's component lists name
actor and model, and its actor data (0x347869ce492dc7da) has where each actor
stands, which is where the recorded net entry stands. `KNOWN` has the rest:
the ones the bounces in the recordings fit (distance to the wall by the way
it was turned), and the discs, which have no actor.

Writes `src/engine/data/prop_shapes.txt`: `shape <name> <x y z ...>` (m) and
`object <christmas 0/1> <set> <entry> <shape>`.
"""
import struct
import sys
from pathlib import Path

sys.path[:0] = [str(p / "echoquest-combat" / "tools") for p in Path(__file__).resolve().parents[2:] if (p / "echoquest-combat" / "tools").is_dir()]
import echopkg  # noqa: E402
import gen_combat_collision as g  # noqa: E402

DATA = Path(__file__).resolve().parents[1] / "src" / "engine" / "data"
ACTORS, MODELS, COMPONENTS = 0x347869CE492DC7DA, 0x2464C4ED290F3268, 0x96832B652460ECDE
M64 = (1 << 64) - 1
SUFFIX = 0x5F3AFFE712DD1399
DISC, ROUND = 0x34918B2B464D6B58, 0x7DBE9F73877F880B
KNOWN = {
    (0, 0xB1C75C04, 0): DISC, (0, 0xB1C75C04, 8): ROUND, (0, 0xB1C75C04, 16): ROUND,
    (0, 0xD33D44B7, 0): DISC, (0, 0xD33D44B7, 1): DISC,
    (0, 0xFC2B4526, 0): 0xC072A194FDF3E8CF, (0, 0xFC2B4526, 1): 0xC072A194FDF3E8CF,
    (0, 0xFC2B4526, 2): ROUND, (0, 0xFC2B4526, 3): ROUND,
    (1, 0xB1C75C04, 0): DISC, (1, 0xB1C75C04, 10): 0x493AD5C876C84FAE,
}  # fmt: skip


def shape_name(model: int) -> int:
    for _ in range(14):
        model = echopkg._T[model >> 56] ^ ((model << 8) & M64)
    return model ^ SUFFIX


def entries(name: str) -> dict:
    d = bytes.fromhex((DATA / name).read_text().strip())
    n = struct.unpack_from("<I", d, 16)[0] // 80
    v = int.from_bytes(d[24:], "little")
    at = lambda q, o: (((q >> o) & 0x7FFFF) - 250000) / 1000
    return {(v >> (284 * i + 11)) & 127: tuple(at(v >> (284 * i), o) for o in (75, 94, 113)) for i in range(n)}


def actors(t: bytes) -> dict:
    """Actor name -> position."""
    w = struct.unpack_from("<400I", t)
    desc, k = [], 0
    while k < 390:
        if w[k + 5] == 1 and w[k + 3] == 0 and w[k + 8] == w[k + 10] > 0 and w[k] % w[k + 8] == 0:
            desc.append((w[k], w[k + 8]))
            k += 11
        else:
            k += 1
    o = len(t) - sum(s for s, _ in desc)
    starts = []
    for s, _ in desc:
        starts.append(o)
        o += s
    at = next(b for b, (s, c) in zip(starts, desc) if s == 48 * c)
    count = next(c for s, c in desc if s == 48 * c)
    out = {}
    for i in range(desc[0][1]):
        n, ix = struct.unpack_from("<QQ", t, starts[0] + 16 * i)
        if ix < count:
            out[n] = struct.unpack_from("<3f", t, at + 48 * ix + 16)
    return out


def main() -> None:
    stock = echopkg.Manifest(Path(sys.argv[1]), "48037dc70b0ecab2")
    jobs = [(stock, ["mpl_lobby_b2", "mpl_lobby_b_arena", "mpl_lobby_b_combat"], [(0, 0xB1C75C04, "props_b1c75c04.hex"), (0, 0xD33D44B7, "props_d33d44b7.hex"), (0, 0xFC2B4526, "props_26452bfc.hex")])]
    if len(sys.argv) > 2:
        jobs.append((echopkg.Manifest(Path(sys.argv[2]), "d09afd15b1c75c04"), [0x41AED057D16A1544], [(1, 0xB1C75C04, "props_b1c75c04_xmas.hex")]))
    every, objects = {}, []
    for m, levels, sets in jobs:
        shapes = {}
        for a in m.A:
            if a[0] == g.CPHYS and 72 < a[3] < 200_000:
                b = [x for x in g.bodies(m.get(a[0], a[1])) if x[4]]
                if b:
                    shapes[a[1]] = [v for x in b for v in x[4]]
        found = []
        for level in levels:
            level = level if isinstance(level, int) else echopkg.sym(level)
            t = m.get(ACTORS, level)
            if not t:
                continue
            at = actors(t)
            for comp in (MODELS, COMPONENTS):
                d = m.get(comp, level) or b""
                u = struct.unpack(f"<{len(d) // 8}Q", d[: len(d) // 8 * 8])
                for i, x in enumerate(u):
                    if x in at:
                        for y in u[i + 1 : i + 5]:
                            for s in (y, shape_name(y)):
                                if s in shapes:
                                    found.append((at[x], s, x))
        every.update(shapes)
        for xmas, set_id, name in sets:
            for n, p in sorted(entries(name).items()):
                near = min(((sum((a - b) ** 2 for a, b in zip(p, q)) ** 0.5, s) for q, s, _ in found), default=(9, 0))
                shape = KNOWN.get((xmas, set_id, n)) or (near[1] if near[0] < 0.1 else None)
                if shape is None:
                    print(f"no shape for {xmas} {set_id:08x} {n}: nearest {near[0]:.2f} m")
                    continue
                objects.append((xmas, set_id, n, shape))
    with (DATA / "prop_shapes.txt").open("w", newline="\n") as f:
        for s in sorted({o[3] for o in objects}):
            f.write(f"shape {s:016x} {' '.join(f'{x:.4f}' for v in dict.fromkeys(map(tuple, every[s])) for x in v)}\n")
        for x, set_id, n, s in objects:
            f.write(f"object {x} {set_id:08x} {n} {s:016x}\n")
    print(len(objects), "objects")


if __name__ == "__main__":
    main()
