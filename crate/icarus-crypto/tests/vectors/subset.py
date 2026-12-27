#!/usr/bin/env python3
"""Cut the published test-vector files down to the parameter sets ICARUS uses.

usage: python3 -I subset.py <folder with the downloaded upstream JSON> <output folder>

The values are copied unchanged; only cases are dropped. See README.md for the upstream commits.
"""
import json
import sys

PARAMS = {"ML-DSA-65", "ML-DSA-87", "ML-KEM-768", "SLH-DSA-SHA2-128s", "SLH-DSA-SHA2-256s"}


def acvp(src, dst, name, per_group):
    with open(f"{src}/{name}.json") as f:
        data = json.load(f)
    groups = []
    for group in data["testGroups"]:
        if group.get("parameterSet") not in PARAMS:
            continue
        # ICARUS uses the FIPS "pure" external interface, not pre-hash or the internal one.
        if "signatureInterface" in group and (
            group["signatureInterface"] != "external" or group["preHash"] != "pure"
        ):
            continue
        tests = group["tests"]
        if any("testPassed" in t for t in tests):
            # keep both accepted and rejected cases
            good = [t for t in tests if t["testPassed"]][:per_group]
            bad = [t for t in tests if not t["testPassed"]][:per_group]
            tests = good + bad
        else:
            tests = tests[:per_group]
        groups.append({**group, "tests": tests})
    write(f"{dst}/{name}.json", {"testGroups": groups})


def write(path, data):
    with open(path, "w") as f:
        json.dump(data, f, separators=(",", ":"))
        f.write("\n")


def main(src, dst):
    for name, per_group in [
        ("ML-DSA-keyGen-FIPS204", 5),
        ("ML-DSA-sigGen-FIPS204", 3),
        ("ML-DSA-sigVer-FIPS204", 3),
        ("ML-KEM-keyGen-FIPS203", 5),
        ("ML-KEM-encapDecap-FIPS203", 5),
        ("SLH-DSA-keyGen-FIPS205", 5),
        ("SLH-DSA-sigGen-FIPS205", 2),
        ("SLH-DSA-sigVer-FIPS205", 2),
    ]:
        acvp(src, dst, name, per_group)
    for name in ["aes_gcm_siv_test", "hkdf_sha384_test"]:
        with open(f"{src}/{name}.json") as f:
            data = json.load(f)
        groups = [g for g in data["testGroups"] if name.startswith("hkdf") or g["keySize"] == 256]
        write(f"{dst}/{name}.json", {"testGroups": groups})


if __name__ == "__main__":
    main(sys.argv[1], sys.argv[2])
