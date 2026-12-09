"""Marks the diag CA as an admin-domain trust anchor by writing the trust settings file directly,
which hosted macOS runners allow because SIP is off (`security authorizationdb write` and
`add-trusted-cert -d` both need a person to authorize since macOS 15)."""
import datetime
import hashlib
import os
import plistlib
import ssl
import sys

ca_pem = sys.argv[1]
target = "/Library/Security/Trust Settings/Admin.plist"
der = ssl.PEM_cert_to_DER_cert(open(ca_pem).read())


def tlv(data, offset):
    tag = data[offset]
    length = data[offset + 1]
    header = 2
    if length & 0x80:
        count = length & 0x7F
        length = int.from_bytes(data[offset + 2 : offset + 2 + count], "big")
        header += count
    return tag, offset + header, offset + header + length


_, body, _ = tlv(der, 0)  # Certificate
_, tbs, _ = tlv(der, body)  # TBSCertificate
cursor = tbs
tag, start, end = tlv(der, cursor)
if tag == 0xA0:  # explicit version
    cursor = end
    tag, start, end = tlv(der, cursor)
serial = der[start:end]
cursor = end
_, _, cursor = tlv(der, cursor)  # signature algorithm
_, _, issuer_end = tlv(der, cursor)
issuer = der[cursor:issuer_end]

settings = {"trustList": {}, "trustVersion": 1}
if os.path.exists(target):
    with open(target, "rb") as handle:
        settings = plistlib.load(handle)
settings.setdefault("trustList", {})[hashlib.sha1(der).hexdigest().upper()] = {
    "issuerName": issuer,
    "serialNumber": serial,
    "modDate": datetime.datetime.now(datetime.timezone.utc).replace(tzinfo=None),
    "trustSettings": [],
}
os.makedirs(os.path.dirname(target), exist_ok=True)
with open(target, "wb") as handle:
    plistlib.dump(settings, handle, fmt=plistlib.FMT_XML)
print(f"wrote {target} with {len(settings['trustList'])} entries")
