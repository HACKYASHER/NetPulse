"""Fetch the exact official Windows sing-box and Xray binaries."""
from pathlib import Path
import hashlib,io,json,os,subprocess,sys,urllib.request,zipfile
ROOT=Path(__file__).resolve().parents[1]
DEST=ROOT/'resources/cores';DEST.mkdir(parents=True,exist_ok=True)
COMPONENTS=[
    ('SagerNet/sing-box','v1.14.7','sing-box-1.14.7-windows-amd64.zip',
     '61b1041bf371c8c275fca15987419110a1a4f4fae3221d89b40c6b4b84cb9924',{
        'sing-box.exe':'314ef85ceff7a847c8c44d99cbfabfb906b1c00e227655ad38b1dbbb2aa563a3',
        'libcronet.dll':'605af9efeb8daeab3926f6c3f34e0f075edf31645e2952be2e2a5dca13a97fc2'}),
    ('XTLS/Xray-core','v26.11.9','Xray-windows-64.zip',
     '1262522266337b824f07beb8e1375786b437683b3890105469088f8e17e0a69d',{
        'xray.exe':'1ca7a2cf61ba2c5d20b21a80d405b57933939751081cb289f07bd8ddf7cc3185'})]
for repo,tag,archive,archive_sha256,files in COMPONENTS:
    if all((DEST/name).is_file() and hashlib.sha256((DEST/name).read_bytes()).hexdigest()==checksum for name,checksum in files.items()):continue
    request=urllib.request.Request(f'https://github.com/{repo}/releases/download/{tag}/{archive}',headers={'User-Agent':'NetPulse-source-build'})
    with urllib.request.urlopen(request,timeout=120) as response:data=response.read(160*1024*1024+1)
    if len(data)>160*1024*1024:raise RuntimeError('Runtime archive exceeds the limit')
    if hashlib.sha256(data).hexdigest()!=archive_sha256:raise RuntimeError('Official runtime archive checksum mismatch')
    with zipfile.ZipFile(io.BytesIO(data)) as source:
        for name,checksum in files.items():
            candidates=[n for n in source.namelist() if n.rsplit('/',1)[-1]==name]
            if len(candidates)!=1:raise RuntimeError('Ambiguous runtime component')
            payload=source.read(candidates[0])
            if hashlib.sha256(payload).hexdigest()!=checksum:raise RuntimeError('Runtime checksum mismatch')
            (DEST/name).write_bytes(payload)
print('Pinned official runtime components verified.')
