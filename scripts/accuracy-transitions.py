#!/usr/bin/env python3
"""Count stable per-reference transitions between two sides of benchmark dumps.

Usage: accuracy-transitions.py BASE_DUMP... -- SLICE_DUMP...
Dumps come from `resolution-accuracy` with KMP_ACCURACY_DUMP set. A reference is
stable on a side when every dump of that side gives it the same result.
"""

import sys

CLASSES = ("gain", "loss", "retarget")
END = "#complete"
EXAMPLES = 20


def parse(lines):
    results = {}
    complete = False
    for line in lines:
        if line.rstrip("\n") == END:
            complete = True
            continue
        complete = False
        fields = line.rstrip("\n").split("\t")
        if len(fields) != 7:
            raise SystemExit(f"malformed dump line: {line!r}")
        results[tuple(fields[:4])] = (fields[5], fields[6])
    if not complete:
        raise SystemExit(f"truncated dump: no {END} line")
    return results


def stable(dumps):
    first, *rest = dumps
    return {
        key: value
        for key, value in first.items()
        if all(other.get(key) == value for other in rest)
    }


def missing(dumps, others):
    """References every dump of one side has and no dump of the other has."""
    in_all = set(dumps[0]).intersection(*dumps[1:])
    return in_all.difference(*others)


def classify(before, after):
    if before == after:
        return None
    if after[0] == "success":
        return "retarget" if before[0] == "success" else "gain"
    return "loss" if before[0] == "success" else None


def compare(base_dumps, slice_dumps):
    lost = missing(base_dumps, slice_dumps) | missing(slice_dumps, base_dumps)
    if lost:
        example = " ".join(sorted(lost)[0])
        raise SystemExit(f"{len(lost)} references exist on one side only: {example}")
    base, sliced = stable(base_dumps), stable(slice_dumps)
    transitions = {name: [] for name in CLASSES}
    for key in sorted(base.keys() & sliced.keys()):
        name = classify(base[key], sliced[key])
        if name:
            transitions[name].append((key, base[key], sliced[key]))
    return base, sliced, transitions


def dump(lines):
    return parse(lines + [END])


def assert_rejected(action):
    try:
        action()
    except SystemExit:
        return
    raise AssertionError("expected the dumps to be rejected")


def self_check():
    gap = ["a.kt\t1\t2\tload\tRepo\tgap\t-"]
    hit = ["a.kt\t1\t2\tload\tRepo\tsuccess\tfile:///b:1:1"]
    flaky = "a.kt\t9\t0\tsave\t-\t"
    base = [dump(gap + [flaky + "gap\t-"]), dump(gap + [flaky + "filtered\t-"])]
    stable_base, _, transitions = compare(base, [dump(hit + [flaky + "gap\t-"])])
    assert len(stable_base) == 1, stable_base
    assert [len(transitions[name]) for name in CLASSES] == [1, 0, 0], transitions
    assert classify(("success", "x"), ("success", "y")) == "retarget"
    assert classify(("success", "x"), ("gap", "-")) == "loss"
    assert_rejected(lambda: compare(base, [dump([flaky + "gap\t-"])]))
    assert_rejected(lambda: parse(gap))
    assert_rejected(lambda: parse([]))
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
