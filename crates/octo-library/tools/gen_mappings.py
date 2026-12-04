import json
import sys

import yaml

src, out_dir = sys.argv[1], sys.argv[2]
data = yaml.safe_load(open(src, encoding="utf-8"))

with open(f"{out_dir}/mappings.expected.json", "w", encoding="utf-8", newline="\n") as f:
    f.write(json.dumps(data, ensure_ascii=False, indent=1, sort_keys=True))
    f.write("\n")


def rs(s):
    return json.dumps(s, ensure_ascii=False)


def row(name, conf):
    aliases = ", ".join(rs(a) for a in conf.get("aliases", []))
    split = conf.get("split")
    split_rs = "None" if split is None else "Some(&[" + ", ".join(rs(s) for s in split) + "])"
    return (
        f"    MappingRow {{ name: {rs(name)}, aliases: &[{aliases}], kind: {rs(conf.get('type', ''))}, "
        f"max_length: {conf.get('maxLength', 0)}, split: {split_rs}, album: {str(conf.get('album', False)).lower()} }},"
    )


lines = [
    "// Generated from Navidrome v0.65.0 resources/mappings.yaml by the command in mappings.rs; do not edit by hand.",
    "",
    "use super::MappingRow;",
    "",
    "pub(super) const ARTISTS_SPLIT: &[&str] = &[" + ", ".join(rs(s) for s in data["artists"]["split"]) + "];",
    "",
    "pub(super) const ROLES_SPLIT: &[&str] = &[" + ", ".join(rs(s) for s in data["roles"]["split"]) + "];",
    "",
    "pub(super) const MAIN: &[MappingRow] = &[",
]
lines += [row(n, c) for n, c in data["main"].items()]
lines += ["];", "", "pub(super) const ADDITIONAL: &[MappingRow] = &["]
lines += [row(n, c) for n, c in data["additional"].items()]
lines += ["];", ""]
with open(f"{out_dir}/mappings_table.rs", "w", encoding="utf-8", newline="\n") as f:
    f.write("\n".join(lines))
print(len(data["main"]), len(data["additional"]))
