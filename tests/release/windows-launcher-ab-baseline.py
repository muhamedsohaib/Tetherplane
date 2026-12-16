import hashlib
from pathlib import Path
p = Path('agent/providers/process/src/session.rs')
s = p.read_text(encoding='utf-8')
patch = "        // Keep the piped Windows child detached from the caller's console.\n        // This does not prevent an application from creating its own UI/console.\n        #[cfg(windows)]\n        command.creation_flags(0x0000_0008); // DETACHED_PROCESS\n\n"
assert s.count(patch) == 1
b = s.replace(patch, '').encode('utf-8')
assert hashlib.sha1(b'blob ' + str(len(b)).encode() + b'\0' + b).hexdigest() == '90b9b4b22ccfb5f25067c2546c835a9bf8d94ad8'
p.write_bytes(b)
print('TP_AB_BASELINE_BLOB_VERIFIED')
