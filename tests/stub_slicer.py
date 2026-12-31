#!/usr/bin/env python3
"""A pretended slicer (SLICER_BIN): a minimal sliced file, plate 1, 1 h 05 min, 12.5 g;
printer model from <data>/stub-sliced-for (default A1 mini). Writes down profiles and model size."""
import json
import os
import sys
import zipfile


def main():
    args = sys.argv[1:]
    data = os.environ["STUB_DATA"]
    machine_process = args[args.index("--load-settings") + 1].split(";")
    filament = args[args.index("--load-filaments") + 1]
    out = args[args.index("--outputdir") + 1]

    def name(path):
        with open(path, encoding="utf-8") as f:
            return json.load(f)["name"]

    with open(os.path.join(data, "stub-calls.jsonl"), "a") as f:
        f.write(json.dumps({"call": "slice", "process": name(machine_process[1]), "filament": name(filament),
                            "size": os.path.getsize(args[-1])}) + "\n")
    wanted = os.path.join(data, "stub-sliced-for")
    model = "Bambu Lab A1 mini"
    if os.path.exists(wanted):
        with open(wanted) as f:
            model = f.read().strip()
    os.makedirs(out, exist_ok=True)
    with zipfile.ZipFile(os.path.join(out, args[args.index("--export-3mf") + 1]), "w") as z:
        z.writestr("Metadata/plate_1.gcode", "; fake\n")
        z.writestr("Metadata/slice_info.config", '<config><plate><metadata key="index" value="1"/>'
                   '<metadata key="prediction" value="3900"/><metadata key="weight" value="12.5"/></plate></config>')
        z.writestr("Metadata/project_settings.config", json.dumps({"printer_model": model}))


if __name__ == "__main__":
    main()
