"""Unpack downloaded tournament archives into one directory per series.

Usage: python3 -I scripts/prepare-series.py <raw dir> <out dir>

Download first, e.g.: gsutil -m cp "gs://aoe2-tournament-replays/tcc3/*" <raw dir>/
Drops replays without the end marker (padded fakes) and byte-identical
duplicates within a series. Prints what was kept and skipped.
"""
import hashlib, os, re, sys, zipfile, collections
MARKER = bytes.fromhex('cea459b105db7b43')
raw, out = sys.argv[1], sys.argv[2]
stats = collections.Counter()
series = collections.defaultdict(dict)  # series -> {sha: (name, data)}

def add(series_name, name, data):
    if not data.endswith(MARKER):
        stats['fake (no end marker)'] += 1
        return
    h = hashlib.sha256(data).hexdigest()
    if h in series[series_name]:
        stats['duplicate within series'] += 1
        return
    series[series_name][h] = (name, data)
    stats['kept'] += 1

for f in sorted(os.listdir(raw)):
    path = os.path.join(raw, f)
    if f.endswith('.zip') or zipfile.is_zipfile(path):
        stem = f[:-4] if f.endswith('.zip') else f
        try:
            with zipfile.ZipFile(path) as z:
                for info in z.infolist():
                    if info.filename.lower().endswith('.aoe2record') and not info.is_dir():
                        add(stem, os.path.basename(info.filename), z.read(info))
        except zipfile.BadZipFile:
            stats['bad zip'] += 1
    elif f.endswith('.aoe2record'):
        # Loose files: series by name without the Discord id and game suffix.
        name = re.sub(r'_G\d+$', '', f.split('_', 1)[1][:-len('.aoe2record')])
        add('loose_' + name, f, open(path, 'rb').read())
    else:
        stats['skipped ' + (os.path.splitext(f)[1] or 'no extension')] += 1

for s, items in series.items():
    if not items:
        continue
    d = os.path.join(out, s)
    os.makedirs(d, exist_ok=True)
    for i, (name, data) in enumerate(items.values()):
        safe = re.sub(r'[^A-Za-z0-9._-]', '_', name)
        open(os.path.join(d, f'{i:02d}_{safe}'), 'wb').write(data)
sizes = collections.Counter(len(v) for v in series.values() if v)
print(dict(stats))
print('series:', sum(sizes.values()), 'games per series:', dict(sorted(sizes.items())))
