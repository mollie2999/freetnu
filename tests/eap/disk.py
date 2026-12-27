#!/usr/bin/env python3
"""What tests/qemu/eap.txt needs in the image: wpa_supplicant, iw and hostapd
(a RADIUS server) from Alpine's packages, eapap (the access point's side,
tests/progs/eapap.c), and certificates made now, for this one test.

    python3 tests/eap/disk.py build/test/eapdir
    (append the directory to a copy of build/initrd.tar; boot with `wlansim wlaneap`)
"""
import os, subprocess, sys

here = os.path.dirname(os.path.abspath(__file__))
root = os.path.join(here, "../..")
sys.path.insert(0, os.path.join(root, "universev2/tools"))
import alpine

out = os.path.abspath(sys.argv[1])
eap = os.path.join(out, "opt/eap")
os.makedirs(eap, exist_ok=True)
index, provides = alpine.load_index()
for name in alpine.closure(["wpa_supplicant", "hostapd", "iw"], index, provides):
    pkg = index[name] if isinstance(name, str) else name
    if pkg.name in ("musl", "busybox", "busybox-binsh"):
        continue
    subprocess.run(["tar", "-xzf", alpine.fetch_apk(pkg), "-C", out, "--exclude", ".*", "--exclude", "usr/share/doc*"], stderr=subprocess.DEVNULL)
subprocess.run(["zig", "cc", "-target", "x86_64-linux-musl", "-static", "-O2", "-Wall", os.path.join(root, "tests/progs/eapap.c"), "-o", os.path.join(out, "usr/bin/eapap")], check=True)

def ssl(*a):
    subprocess.run(["openssl", *a], cwd=eap, check=True, stderr=subprocess.DEVNULL)
def write(name, text):
    open(os.path.join(eap, name), "w").write(text)

ssl("req", "-x509", "-newkey", "rsa:2048", "-nodes", "-keyout", "ca.key", "-out", "ca.pem", "-days", "3650", "-subj", "/CN=FreeTNU test CA")
for k in ("server", "client"):
    write(f"{k}.ext", f"subjectAltName=DNS:{k}.freetnu.test\nextendedKeyUsage={k}Auth\n")
    ssl("req", "-newkey", "rsa:2048", "-nodes", "-keyout", f"{k}.key", "-out", f"{k}.csr", "-subj", f"/CN={k}.freetnu.test")
    ssl("x509", "-req", "-in", f"{k}.csr", "-CA", "ca.pem", "-CAkey", "ca.key", "-CAcreateserial", "-days", "3650", "-extfile", f"{k}.ext", "-out", f"{k}.pem")
write("hostapd.conf", """driver=none
ieee8021x=1
eap_server=1
eap_user_file=/opt/eap/users
ca_cert=/opt/eap/ca.pem
server_cert=/opt/eap/server.pem
private_key=/opt/eap/server.key
radius_server_clients=/opt/eap/clients
radius_server_auth_port=1812
""")
write("clients", "0.0.0.0/0 testing\n")
write("users", """"client.freetnu.test" TLS
* PEAP,TTLS,TLS
"alice" MSCHAPV2,TTLS-PAP,TTLS-MSCHAPV2 "wonder-land" [2]
""")
write("psk.conf", 'ctrl_interface=/run/wpa_supplicant\nnetwork={\n\tssid="FreeTNU-WPA2"\n\tpsk="freetnu-wifi"\n}\n')
print(out)
