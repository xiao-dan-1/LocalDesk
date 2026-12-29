#!/usr/bin/env python3
"""Verify the actual PE32+ resource tree without loading or executing the binary."""
import struct
import sys
import xml.etree.ElementTree as ET
from pathlib import Path


def require(condition, reason):
    if not condition:
        raise ValueError(reason)


def resources(pe):
    def read(fmt, pos):
        return struct.unpack_from('<' + fmt, pe, pos)

    require(pe[:2] == b'MZ', 'missing DOS header')
    header, = read('I', 0x3c)
    require(pe[header:header+4] == b'PE\0\0', 'invalid PE signature')
    machine, count, size = read('HH12xH', header+4)
    opt = header+24
    require(machine == 0x8664 and size >= 136 and read('H', opt)[0] == 0x20b,
            'expected x86_64 PE32+')
    require(read('I', opt+108)[0] >= 3, 'missing resource data directory')
    rva, length = read('II', opt+128)
    for i in range(count):
        name, virtual, start, raw, offset = read('8sIIII', opt+size+i*40)
        if name.rstrip(b'\0') == b'.rsrc':
            break
    else:
        raise ValueError('missing .rsrc section')
    require(start <= rva and 16 <= length and rva+length <= start+min(raw, virtual)
            and offset+raw <= len(pe), 'resource directory outside .rsrc')
    base = offset + rva - start

    def bounds(at, n):
        require(at >= 0 and at+n <= length, 'resource offset out of bounds')
        return base+at

    def entries(at, directory):
        named, ids = read('HH', bounds(at, 16)+12)
        bounds(at+16, (named+ids)*8)
        result = {}
        for i in range(named, named+ids):
            key, value = read('II', base+at+16+i*8)
            require(key not in result and key <= 65535, 'invalid resource ID')
            require(bool(value >> 31) == directory, 'invalid resource depth')
            result[key] = value & 0x7fffffff
        return result

    types = entries(0, True)

    def blobs(kind, label):
        require(kind in types, 'missing '+label)
        result = {}
        for number, at in entries(types[kind], True).items():
            languages = entries(at, False)
            require(languages, 'empty '+label)
            result[number] = []
            for ptr in languages.values():
                address, n = read('II', bounds(ptr, 16))
                pos = bounds(address-rva, n)
                require(n, 'empty '+label+' data')
                result[number].append(pe[pos:pos+n])
        return result

    icons = blobs(3, 'RT_ICON')
    require(len(icons) >= 4, 'too few RT_ICON entries')
    groups = blobs(14, 'RT_GROUP_ICON')
    require(groups, 'empty RT_GROUP_ICON')
    sizes = set()
    for group in groups.values():
        for data in group:
            reserved, kind, frames = struct.unpack_from('<HHH', data)
            require((reserved, kind) == (0, 1) and frames >= 4 and len(data) == 6+frames*14,
                    'invalid RT_GROUP_ICON frame count')
            seen = set()
            for i in range(frames):
                w, h, n, ref = struct.unpack_from('<BB6xIH', data, 6+14*i)
                require(w == h and ref in icons, 'bad RT_GROUP_ICON reference')
                edge = w or 256
                for png in icons[ref]:
                    require(len(png) == n and png.startswith(b'\x89PNG\r\n\x1a\n')
                            and struct.unpack_from('>II', png, 16) == (edge, edge),
                            'invalid RT_ICON PNG')
                seen.add(edge)
            require(len(seen) >= 4, 'not enough distinct icon sizes')
            sizes.update(seen)

    manifests = blobs(24, 'RT_MANIFEST')
    require(1 in manifests, 'missing RT_MANIFEST id=1')
    for data in manifests[1]:
        xml = data.decode('utf-8')
        require('requireAdministrator' not in xml, 'forbidden requireAdministrator')
        root = ET.fromstring(xml)
        levels = root.findall('.//{urn:schemas-microsoft-com:asm.v3}requestedExecutionLevel')
        require(len(levels) == 1 and levels[0].get('level') == 'asInvoker'
                and levels[0].get('uiAccess') == 'false', 'expected asInvoker')
        dpi = root.findall('.//{http://schemas.microsoft.com/SMI/2016/WindowsSettings}dpiAwareness')
        require(len(dpi) == 1 and (dpi[0].text or '').strip() == 'PerMonitorV2',
                'missing PerMonitorV2')
    print(f'PASS: RT_ICON={len(icons)} RT_GROUP_ICON={sorted(sizes)} '
          'RT_MANIFEST=1 PerMonitorV2 asInvoker')


if __name__ == '__main__':
    try:
        resources(Path(sys.argv[1]).read_bytes())
    except (IndexError, OSError, ValueError, struct.error, ET.ParseError) as error:
        sys.exit(f'ERROR: PE resources: {error}')
