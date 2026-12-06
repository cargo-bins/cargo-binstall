# Makes an sshsig (namespace "file", sha512, rsa-sha2-512) whose RSA signature
# is one byte shorter than the 2048-bit modulus (leading zero stripped), as some
# agents produce. OpenSSH left-pads and accepts it, and so does binstall.
# Usage, from this directory: python3 -I generate_short_rsa.py message
import base64, hashlib, struct, sys
from cryptography.hazmat.primitives.asymmetric import rsa, padding
from cryptography.hazmat.primitives import hashes

msg = open(sys.argv[1], 'rb').read()
s = lambda b: struct.pack('>I', len(b)) + b
mp = lambda i: s(i.to_bytes((i.bit_length() + 8) // 8, 'big'))
signed = b'SSHSIG' + s(b'file') + s(b'') + s(b'sha512') + s(hashlib.sha512(msg).digest())
while True:  # ~1 in 256 keys gives a signature with a leading zero byte
    key = rsa.generate_private_key(public_exponent=65537, key_size=2048)
    sig = key.sign(signed, padding.PKCS1v15(), hashes.SHA512())
    if sig[0] == 0:
        break
pub = key.public_key().public_numbers()
blob = s(b'ssh-rsa') + mp(pub.e) + mp(pub.n)
sigblob = s(b'rsa-sha2-512') + s(sig.lstrip(b'\0'))
full = b'SSHSIG' + struct.pack('>I', 1) + s(blob) + s(b'file') + s(b'') + s(b'sha512') + s(sigblob)
b64 = base64.b64encode(full).decode()
open('rsa-short.sig', 'w').write('-----BEGIN SSH SIGNATURE-----\n' + ''.join(b64[i:i + 70] + '\n' for i in range(0, len(b64), 70)) + '-----END SSH SIGNATURE-----\n')
open('rsa-short.pub', 'w').write('ssh-rsa ' + base64.b64encode(blob).decode() + ' binstall-test-rsa-short\n')
