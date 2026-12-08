"""Compact GeoNames cities15000 into backchat's places table.

Output (UTF-8, tab separated, one record per line):
  C <tab> code <tab> country name
  R <tab> region name                  (regions are numbered in order, from 0)
  <name> <tab> <ascii or empty> <tab> lat <tab> lon <tab> country code <tab> region index or empty <tab> population
"""
import sys, zlib

src = sys.argv[1]
out = sys.argv[2]

countries = {}
for line in open(f"{src}/countryInfo.txt", encoding="utf-8"):
    if line.startswith("#"):
        continue
    f = line.rstrip("\n").split("\t")
    if len(f) > 4:
        countries[f[0]] = f[4]

admin1 = {}
for line in open(f"{src}/admin1CodesASCII.txt", encoding="utf-8"):
    f = line.rstrip("\n").split("\t")
    admin1[f[0]] = f[1]

regions, region_ix, rows, used = [], {}, [], set()
for line in open(f"{src}/cities15000.txt", encoding="utf-8"):
    f = line.rstrip("\n").split("\t")
    name, ascii_name, lat, lon, cc, a1, pop = f[1], f[2], float(f[4]), float(f[5]), f[8], f[10], int(f[14] or 0)
    key = f"{cc}.{a1}"
    rix = ""
    if key in admin1:
        if key not in region_ix:
            region_ix[key] = len(regions)
            regions.append(admin1[key])
        rix = str(region_ix[key])
    used.add(cc)
    rows.append((name, "" if ascii_name == name else ascii_name, f"{lat:.3f}", f"{lon:.3f}", cc, rix, str(pop)))

lines = [f"C\t{cc}\t{countries.get(cc, cc)}" for cc in sorted(used)]
lines += [f"R\t{r}" for r in regions]
rows.sort(key=lambda r: -int(r[6]))
lines += ["\t".join(r) for r in rows]
data = ("\n".join(lines) + "\n").encode("utf-8")
open(out, "wb").write(zlib.compress(data, 9))
print(len(rows), "cities", len(regions), "regions", len(used), "countries", len(data), "raw", len(zlib.compress(data, 9)), "zlib")
