#!/usr/bin/env python3
"""Count stable per-reference transitions between two sides of benchmark dumps.

Usage: accuracy-transitions.py BASE_DUMP... -- SLICE_DUMP...
Dumps come from `resolution-accuracy` with KMP_ACCURACY_DUMP set. A reference is
stable on a side when every dump of that side gives it the same result.
"""

import sys

CLASSES = ("gain", "loss", "retarget")
EXAMPLES = 20


def parse(lines):
    results = {}
    for line in lines:
        fields = line.rstrip("\n").split("\t")
        if len(fields) != 7:
            raise SystemExit(f"malformed dump line: {line!r}")
        results[tuple(fields[:4])] = (fields[5], fields[6])
    return results


def stable(dumps):
    first, *rest = dumps
    return {
        key: value
        for key, value in first.items()
        if all(other.get(key) == value for other in rest)
    }


def classify(before, after):
    if before == after:
        return None
    if after[0] == "success":
        return "retarget" if before[0] == "success" else "gain"
    return "loss" if before[0] == "success" else None


def compare(base_dumps, slice_dumps):
    base, sliced = stable(base_dumps), stable(slice_dumps)
    transitions = {name: [] for name in CLASSES}
    for key in sorted(base.keys() & sliced.keys()):
        name = classify(base[key], sliced[key])
        if name:
            transitions[name].append((key, base[key], sliced[key]))
    return base, sliced, transitions


def self_check():
    gap = ["a.kt\t1\t2\tload\tRepo\tgap\t-"]
    hit = ["a.kt\t1\t2\tload\tRepo\tsuccess\tfile:///b:1:1"]
    flaky = "a.kt\t9\t0\tsave\t-\t"
    base = [parse(gap + [flaky + "gap\t-"]), parse(gap + [flaky + "filtered\t-"])]
    stable_base, _, transitions = compare(base, [parse(hit + [flaky + "gap\t-"])])
    assert len(stable_base) == 1, stable_base
    assert [len(transitions[name]) for name in CLASSES] == [1, 0, 0], transitions
    assert classify(("success", "x"), ("success", "y")) == "retarget"
    assert classify(("success", "x"), ("gap", "-")) == "loss"
    print("self-check ok")


def read(path):
    with open(path, encoding="utf-8") as handle:
        return parse(handle)


def main(arguments):
    if arguments == ["--self-check"]:
        return self_check()
    if "--" not in arguments:
        raise SystemExit(__doc__)
    split = arguments.index("--")
    base_paths, slice_paths = arguments[:split], arguments[split + 1:]
    if not base_paths or not slice_paths:
        raise SystemExit(__doc__)
    base, sliced, transitions = compare(
        [read(path) for path in base_paths], [read(path) for path in slice_paths]
    )
    print(f"stable references: base {len(base)}, slice {len(sliced)}")
    for name in CLASSES:
        print(f"{name}: {len(transitions[name])}")
        for key, before, after in transitions[name][:EXAMPLES]:
            print("  " + " ".join(key) + f"  {' '.join(before)} -> {' '.join(after)}")


if __name__ == "__main__":
    main(sys.argv[1:])
