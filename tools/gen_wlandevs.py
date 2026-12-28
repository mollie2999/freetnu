#!/usr/bin/env python3
"""Build FreeTNU's wireless device database from the BSD kernels' sources.

usage: tools/gen_wlandevs.py <dir with freebsd/ openbsd/ netbsd/ checkouts>
       tools/gen_wlandevs.py --more     (what is there, and the cards that the
              images in build/kmods/modules.wlan and the second numbers in
              kernel/compat/bsd/freetnu/usb.c and pci_machdep.c add)

It reads the match tables of every 802.11 driver of OpenBSD, NetBSD and
FreeBSD (native net80211 drivers and FreeBSD's LinuxKPI ports: iwlwifi,
rtw88, rtw89, mt76, ath10k/11k/12k), resolves symbolic IDs through each
system's pcidevs/usbdevs, and writes:

  kernel/src/drivers/wlan/ids.rs   compact tables the kernel matches at boot
  rootfs/usr/share/misc/wlandevs   one line per device, read by `wifi hw`

Only device IDs and names are extracted (facts, not code); the driver code
itself is not copied. Cards for which none of the three has a driver, and
FreeTNU has one that was written for Linux, are listed below (LINUX).
"""
import os, re, sys
from collections import defaultdict

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))

# driver -> (description, firmware needed, family)
DRIVERS = {
    "iwm":     ("Intel Wireless 7260/3160/3165/3168/7265/8260/8265/9260/9560 (802.11ac)", "iwm-firmware", "intel"),
    "iwx":     ("Intel Wi-Fi 6/6E AX200/AX201/AX210/AX211 and 9560 (802.11ax)", "iwx-firmware", "intel"),
    "iwn":     ("Intel WiFi Link 4965/5x00/6x00/100/1000/2x00/130 (802.11n)", "iwn-firmware", "intel"),
    "wpi":     ("Intel PRO/Wireless 3945ABG", "wpi-firmware", "intel"),
    "ipw":     ("Intel PRO/Wireless 2100", "ipw-firmware", "intel"),
    "iwi":     ("Intel PRO/Wireless 2200BG/2225BG/2915ABG", "iwi-firmware", "intel"),
    "iwlwifi": ("Intel Wi-Fi 7 BE200/BE201/BE202/BE211 (802.11be)", "iwlwifi-firmware", "intel"),
    "ath":     ("Atheros AR5210/AR5211/AR5212/AR5413/AR5416/AR9xxx (802.11a/b/g/n)", "", "atheros"),
    "athn":    ("Atheros AR9xxx 802.11n (AR5008/AR9280/AR9285/AR9287/AR9271/AR7010)", "athn-firmware (USB)", "atheros"),
    "ath9k":   ("Atheros AR9300/AR9462/AR9485/AR9565/AR9580 and older (802.11n, from Linux)", "", "atheros"),
    "ath10k":  ("Qualcomm Atheros QCA988x/QCA6174/QCA9377/QCA99x0 (802.11ac, FreeBSD LinuxKPI)", "ath10k-firmware", "qualcomm"),
    "ath11k":  ("Qualcomm QCA6390/WCN6855/QCN9074 (802.11ax, FreeBSD LinuxKPI)", "ath11k-firmware", "qualcomm"),
    "ath12k":  ("Qualcomm WCN7850/QCN9274 (802.11be, FreeBSD LinuxKPI)", "ath12k-firmware", "qualcomm"),
    "qwx":     ("Qualcomm QCA6390/WCN6855/QCA2066/QCA6698AQ 802.11ax (OpenBSD)", "qwx-firmware", "qualcomm"),
    "qwz":     ("Qualcomm WCN7850 802.11be (OpenBSD)", "qwz-firmware", "qualcomm"),
    "bwfm":    ("Broadcom/Cypress FullMAC BCM43xx (PCIe, USB, SDIO)", "bwfm-firmware (brcmfmac)", "broadcom"),
    "brcmsmac": ("Broadcom BCM4313/BCM43224/BCM43225 (802.11n softmac, from Linux)", "brcmsmac-firmware", "broadcom"),
    "bwi":     ("Broadcom AirForce BCM4301/4306/4309/4318 (softmac)", "bwi-firmware", "broadcom"),
    "bwn":     ("Broadcom BCM43xx softmac (FreeBSD)", "bwn-firmware", "broadcom"),
    "malo":    ("Marvell Libertas 88W8335/88W8310", "malo-firmware", "marvell"),
    "mwl":     ("Marvell 88W8363 802.11n (FreeBSD)", "mwl-firmware", "marvell"),
    "mwx":     ("MediaTek MT7921/MT7922 802.11ax (OpenBSD)", "mwx-firmware", "mediatek"),
    "mt76":    ("MediaTek MT7603/MT7610/MT7612/MT7615/MT7630/MT7650/MT7663/MT7902/MT7921/MT7922/MT7925/MT7927 (Linux)", "mt76-firmware", "mediatek"),
    "mtw":     ("MediaTek MT7601U USB", "mtw-firmware", "mediatek"),
    "ral":     ("Ralink RT2560/RT2561/RT2661/RT2860/RT3090/RT3290/RT3592/RT5390", "ral-firmware", "ralink"),
    "ural":    ("Ralink RT2500USB", "", "ralink"),
    "rum":     ("Ralink RT2501USB/RT2601USB", "rum-firmware", "ralink"),
    "run":     ("Ralink/MediaTek RT2700/RT2800/RT3000/RT3500/RT3900/RT5300/RT5500 USB", "run-firmware", "ralink"),
    "rtwn":    ("Realtek RTL8188CE/RTL8192CE/RTL8188EE (PCI) and RTL8188CU/EU/FU/8192CU/EU/8812AU/8821AU (USB, FreeBSD)", "rtwn-firmware", "realtek"),
    "urtwn":   ("Realtek RTL8188CU/RTL8188EU/RTL8188RU/RTL8192CU/RTL8192EU USB", "urtwn-firmware", "realtek"),
    "rse":     ("Realtek RTL8191SE/RTL8192SE (802.11b/g here)", "rse-firmware", "realtek"),
    "rsu":     ("Realtek RTL8188SU/RTL8191SU/RTL8192SU USB", "rsu-firmware", "realtek"),
    "urtw":    ("Realtek RTL8187L/RTL8187B USB", "", "realtek"),
    "rtw":     ("Realtek RTL8180L/RTL8185 (802.11b/g)", "", "realtek"),
    "rtw88":   ("Realtek RTL8822BE/CE, RTL8821CE, RTL8723BE/DE, RTL8812AE, RTL8821AE, RTL8192EE, RTL8814AE and USB/SDIO variants (Linux)", "rtw88-firmware", "realtek"),
    "rtw89":   ("Realtek RTL8852AE/BE/CE, RTL8851BE, RTL8922AE (802.11ax/be, FreeBSD LinuxKPI)", "rtw89-firmware", "realtek"),
    "otus":    ("Atheros AR9170 USB 802.11n", "otus-firmware", "atheros"),
    "uath":    ("Atheros AR5005UG/AR5005UX USB (AR5523)", "uath-firmware", "atheros"),
    "atu":     ("Atmel AT76C50x USB", "", "atmel"),
    "upgt":    ("Conexant/Intersil Prism GT USB", "upgt-firmware", "intersil"),
    "pgt":     ("Conexant/Intersil Prism GT/Duette/Indigo (PCI, CardBus)", "pgt-firmware", "intersil"),
    "zyd":     ("ZyDAS ZD1211/ZD1211B USB", "", "zydas"),
    "acx":     ("Texas Instruments ACX100/ACX111", "acx-firmware", "ti"),
    "atw":     ("ADMtek ADM8211", "", "admtek"),
    "an":      ("Aironet 4500/4800/340/350", "", "aironet"),
    "wi":      ("Lucent Hermes / Intersil Prism2/2.5/3 / Symbol Spectrum24", "", "hermes"),
}

# known elsewhere, and no driver of ours (Linux's are GPL only, or there is only the maker's): so that
# `wifi hw` names the card and says that, instead of nothing
NONE = {
    "rtl8192e":  ("Realtek RTL8190/RTL8192E (802.11n)", "realtek", [("pci", 0x10ec, 0x8190, "Realtek RTL8190"), ("pci", 0x10ec, 0x8192, "Realtek RTL8192E")]),
    "rtl8192de": ("Realtek RTL8192DE/RTL8192DU (802.11n)", "realtek", [("pci", 0x10ec, 0x8193, "Realtek RTL8192DE"), ("pci", 0x10ec, 0x002b, "Realtek RTL8188DE"), ("usb", 0x0bda, 0x8193, "Realtek RTL8192DU"), ("usb", 0x0bda, 0x8194, "Realtek RTL8192DU"), ("usb", 0x0bda, 0x8111, "Realtek RTL8192DU"), ("usb", 0x0bda, 0x0193, "Realtek RTL8192DE"), ("usb", 0x2001, 0x330c, "D-Link RTL8192DU")]),
    "rtl8187se": ("Realtek RTL8187SE (802.11g)", "realtek", [("pci", 0x10ec, 0x8199, "Realtek RTL8187SE")]),
    "rtl8723au": ("Realtek RTL8723AU (802.11n)", "realtek", [("usb", 0x0bda, p, "Realtek RTL8723AU") for p in (0x8724, 0x1724, 0x0724)]),
    "mwifiex":   ("Marvell/NXP 88W8766/8797/8801/8897/8997 (802.11ac)", "marvell", [("pci", 0x11ab, 0x2b30, "Marvell 88W8766"), ("pci", 0x11ab, 0x2b38, "Marvell 88W8897"), ("pci", 0x1b4b, 0x2b42, "Marvell 88W8997")]
                  + [("usb", 0x1286, p, n) for p, n in ((0x2041, "Marvell 88W8766U"), (0x2042, "Marvell 88W8766U"), (0x2043, "Marvell 88W8797U"), (0x2044, "Marvell 88W8797U"), (0x2045, "Marvell 88W8897U"), (0x2046, "Marvell 88W8897U"), (0x2049, "Marvell 88W8801U"), (0x204a, "Marvell 88W8801U"), (0x204d, "Marvell 88W8997U"), (0x204e, "Marvell 88W8997U"))]),
    "mwl8k":     ("Marvell 88W8363/88W8366/88W8764 (802.11n)", "marvell", [("pci", 0x11ab, p, "Marvell TOPDOG") for p in (0x2a2b, 0x2a30, 0x2a40, 0x2a41, 0x2a42, 0x2a43)]),
    "wl":        ("Broadcom BCM43xx (802.11n and ac) that only the driver of Broadcom itself knows", "broadcom", [("pci", 0x14e4, p, "Broadcom " + n) for p, n in ((0x4315, "BCM4312"), (0x4322, "BCM4322"), (0x4328, "BCM4321"), (0x4329, "BCM4321"), (0x432a, "BCM4321"), (0x432b, "BCM4322"), (0x432c, "BCM4322"), (0x4331, "BCM4331"), (0x4350, "BCM43222"), (0x4351, "BCM43222"), (0x4358, "BCM43227"), (0x4359, "BCM43228"), (0x4360, "BCM4360"), (0x4365, "BCM43142"), (0x43a0, "BCM4360"), (0x43a9, "BCM43217"), (0x43aa, "BCM43131"), (0x43b1, "BCM4352"))]),
    "wil6210":   ("Wilocity/Qualcomm 60 GHz (802.11ad)", "qualcomm", [("pci", 0x1ae9, 0x0302, "Wilocity Marlon"), ("pci", 0x1ae9, 0x0310, "Wilocity wil6210"), ("pci", 0x17cb, 0x1201, "Qualcomm wil6436")]),
}
LINUX = [
    ("pci", 0x10ec, 0x8812, "rtw88", "rtw8812ae"),
    ("pci", 0x10ec, 0x8821, "rtw88", "rtw8821ae"),
    ("pci", 0x10ec, 0x818b, "rtw88", "rtw8192ee"),
    ("pci", 0x10ec, 0xb723, "rtw88", "rtw8723be"),
    ("pci", 0x17cb, 0x1101, "qwx", "Qualcomm QCA6390"),
    ("pci", 0x14e4, 0x0576, "brcmsmac", "Broadcom BCM43224"),
    ("pci", 0x14e4, 0x4313, "brcmsmac", "Broadcom BCM4313"),
    ("pci", 0x14e4, 0x4353, "brcmsmac", "Broadcom BCM43224"),
    ("pci", 0x14e4, 0x4357, "brcmsmac", "Broadcom BCM43225"),
    ("pci", 0x14e4, 0x4727, "brcmsmac", "Broadcom BCM4313"),
    ("pci", 0x14e4, 0xa8d8, "brcmsmac", "Broadcom BCM43224"),
    ("pci", 0x14e4, 0x4354, "bwfm", "Broadcom BCM4354"),
    ("pci", 0x14e4, 0x4355, "bwfm", "Broadcom BCM4355"),
    ("pci", 0x14e4, 0x43c3, "bwfm", "Broadcom BCM4366"),
    ("pci", 0x14e4, 0x43c4, "bwfm", "Broadcom BCM4366"),
    ("pci", 0x14e4, 0x43c5, "bwfm", "Broadcom BCM4366"),
    ("pci", 0x14e4, 0x43ca, "bwfm", "Broadcom BCM4365"),
    ("pci", 0x14e4, 0x43cb, "bwfm", "Broadcom BCM4365"),
    ("pci", 0x14e4, 0x43cc, "bwfm", "Broadcom BCM4365"),
    ("pci", 0x14e4, 0x43d3, "bwfm", "Broadcom BCM43567"),
    ("pci", 0x14e4, 0x43d9, "bwfm", "Broadcom BCM43570"),
    ("pci", 0x14e4, 0x43dc, "bwfm", "Broadcom BCM4355"),
    ("pci", 0x14e4, 0x43df, "bwfm", "Broadcom BCM4354"),
    ("pci", 0x14e4, 0x43e9, "bwfm", "Broadcom BCM4358"),
    ("pci", 0x14e4, 0x43ef, "bwfm", "Broadcom BCM4359"),
    ("pci", 0x14e4, 0x4415, "bwfm", "Broadcom BCM43596"),
    ("pci", 0x14e4, 0x4417, "bwfm", "Broadcom BCM54591"),
    ("pci", 0x14e4, 0x4464, "bwfm", "Broadcom BCM4364"),
    ("pci", 0x14e4, 0x4488, "bwfm", "Broadcom BCM4377"),
    ("pci", 0x14e4, 0x449d, "bwfm", "Broadcom BCM43752"),
    ("pci", 0x14e4, 0xaa31, "bwfm", "Broadcom BCM43570"),
]

# who made a card, and the chips on those of which no database has a name
VENDORS = {
    0x03f0: "HP", 0x0409: "NEC", 0x0411: "Buffalo", 0x043e: "LG", 0x045e: "Microsoft", 0x0471: "Philips", 0x04bb: "I-O Data",
    0x04da: "Panasonic", 0x04e8: "Samsung", 0x050d: "Belkin", 0x056e: "Elecom", 0x057c: "AVM", 0x0586: "ZyXEL", 0x06f8: "Hercules",
    0x0777: "Ubiquiti", 0x0789: "Logitec", 0x079b: "Sagem", 0x07b8: "AboCom", 0x07d1: "D-Link", 0x083a: "Accton", 0x0846: "Netgear",
    0x08dd: "Billionton", 0x0930: "Toshiba", 0x0b05: "ASUS", 0x0b48: "ITTIM", 0x0bda: "Realtek", 0x0cde: "Z-Com", 0x0cf3: "Atheros",
    0x0db0: "MSI", 0x0df6: "Sitecom", 0x0e66: "Hawking", 0x0e8d: "MediaTek", 0x1058: "Western Digital", 0x1186: "D-Link",
    0x13b1: "Linksys", 0x13d3: "AzureWave", 0x1432: "Edimax", 0x1462: "MSI", 0x148f: "Ralink", 0x14b2: "Ralink", 0x14c3: "MediaTek",
    0x157e: "TRENDnet", 0x168c: "Qualcomm Atheros", 0x1690: "Askey", 0x1740: "Senao", 0x177f: "Sweex", 0x1799: "Belkin",
    0x1814: "Ralink", 0x18e8: "Qcom", 0x1b75: "AirLive", 0x1eda: "AirTies", 0x2001: "D-Link", 0x2019: "Planex", 0x20f4: "TRENDnet",
    0x2357: "TP-Link", 0x293c: "Comcast", 0x2c4e: "Mercusys", 0x35bc: "TP-Link", 0x7392: "Edimax", 0x8086: "Intel",
}
CHIPS = {
    (0x14c3, 0x0738): "MediaTek MT7927", (0x14c3, 0x6639): "MediaTek MT6639", (0x0b48, 0x7922): "ITTIM MT7922",
    (0x168c, 0x003c): "Qualcomm Atheros QCA988x", (0x168c, 0x003e): "Qualcomm Atheros QCA6174", (0x168c, 0x0040): "Qualcomm Atheros QCA99x0",
    (0x168c, 0x0041): "Qualcomm Atheros QCA6164", (0x168c, 0x0042): "Qualcomm Atheros QCA9377", (0x168c, 0x0046): "Qualcomm Atheros QCA9984",
    (0x168c, 0x0050): "Qualcomm Atheros QCA9887", (0x168c, 0x0056): "Qualcomm Atheros QCA9888", (0x0777, 0x11ac): "Ubiquiti QCA988x",
    (0x8086, 0x272b): "Intel Wi-Fi 7 BE200",
}
CHIPS.update({(0x14c3, p): f"MediaTek MT{p:04X}" for p in (0x7602, 0x7603, 0x7610, 0x7611, 0x7612, 0x7615, 0x7630, 0x7650, 0x7662, 0x7663, 0x7902, 0x7927, 0x7928, 0x7935)})
CHIPS.update({(0x8086, p): "Intel Wi-Fi 7" for p in (0x4d40, 0x6e70, 0xa840, 0xd240, 0xd340, 0xe340, 0xe440)})

def numeric(s):
    s = s.strip().strip("()")
    try: return int(s, 0)
    except ValueError: return None

def parse_devs(path, kind):
    """pcidevs/usbdevs: vendor NAME 0xID desc / product VENDOR NAME 0xID desc"""
    vendors, products, vname = {}, {}, {}
    if not os.path.exists(path): return vendors, products, vname
    for line in open(path, encoding="latin-1"):
        f = line.split(None, 3)
        if len(f) >= 3 and f[0] == "vendor":
            v = numeric(f[2])
            if v is not None:
                vendors[f[1]] = v; vname[f[1]] = (f[3].strip() if len(f) > 3 else f[1])
        elif len(f) >= 3 and f[0] == "product":
            g = line.split(None, 4)
            if len(g) >= 4:
                p = numeric(g[3])
                if p is not None: products[g[1] + "_" + g[2]] = (p, g[4].strip() if len(g) > 4 else g[2])
    return vendors, products, vname

PAIR = re.compile(r"\b(PCI|USB)_VENDOR_(\w+)\s*,\s*(?:PCI|USB)_PRODUCT_(\w+)")
DEFINE = re.compile(r"#\s*define\s+(\w+)\s*\(\s*(\w+)\s*,\s*(\w+)[^)]*\)(.*)")

def read(p):
    try: return open(p, encoding="latin-1").read()
    except OSError: return ""

def driver_of(fname):
    n = os.path.basename(fname)
    n = re.sub(r"^if_", "", n); n = re.sub(r"\.c$", "", n)
    n = re.sub(r"_(pci|usb|cardbus|sdio)$", "", n)
    return {"ral_usb": "ural"}.get(n, n)

def bsd_native(osname, base, entries):
    pv, pp, pvn = parse_devs(f"{base}/sys/dev/pci/pcidevs", "pci")
    uv, up, uvn = parse_devs(f"{base}/sys/dev/usb/usbdevs", "usb")
    for sub in ("pci", "usb", "cardbus", "sdmmc"):
        d = f"{base}/sys/dev/{sub}"
        if not os.path.isdir(d): continue
        for fn in sorted(os.listdir(d)):
            if not (fn.startswith("if_") and fn.endswith(".c")): continue
            src = read(f"{d}/{fn}")
            if "net80211/ieee80211_var.h" not in src: continue
            drv = driver_of(fn)
            if osname == "openbsd" and fn == "if_ral.c": drv = "ural"
            if osname == "freebsd" and fn == "if_ral.c": drv = "ural"
            bus = "usb" if sub == "usb" else "sdio" if sub == "sdmmc" else "pci"
            add_pairs(osname, drv, bus, src, pv, pp, pvn, uv, up, uvn, entries)
    # FreeBSD keeps most drivers in their own directories
    if osname == "freebsd":
        for drv in ("iwm", "iwn", "iwx", "wpi", "ipw", "iwi", "malo", "mwl", "bwi", "bwn", "ral", "otus", "rtwn", "ath"):
            d = f"{base}/sys/dev/{drv}"
            if not os.path.isdir(d): continue
            for dp, _, fs in os.walk(d):
                for fn in fs:
                    if not fn.endswith((".c", ".h")): continue
                    src = read(os.path.join(dp, fn))
                    bus = "usb" if "/usb" in dp or "usb" in fn else "pci"
                    add_pairs(osname, drv, bus, src, pv, pp, pvn, uv, up, uvn, entries)
                    add_hex_tables(osname, drv, bus, src, entries)
        d = f"{base}/sys/dev/usb/wlan"
        if os.path.isdir(d):
            for fn in os.listdir(d):
                if fn.startswith("if_") and fn.endswith(".c"):
                    add_pairs(osname, driver_of(fn), "usb", read(f"{d}/{fn}"), pv, pp, pvn, uv, up, uvn, entries)

def add_pairs(osname, drv, bus, src, pv, pp, pvn, uv, up, uvn, entries):
    vt, pt, vn = (uv, up, uvn) if bus == "usb" else (pv, pp, pvn)
    found = [(v, p) for (_, v, p) in PAIR.findall(src)]
    # helper macros such as URTWN_DEV(v, p) -> USB_VENDOR_##v, USB_PRODUCT_##v##_##p
    for m in DEFINE.finditer(src.replace("\\\n", " ")):
        name, a, b, body = m.groups()
        if f"_VENDOR_##{a}" in body and f"_PRODUCT_##{a}##_##{b}" in body:
            for c in re.finditer(r"\b%s\(\s*(\w+)\s*,\s*(\w+)" % re.escape(name), src):
                found.append((c.group(1), c.group(1) + "_" + c.group(2)))
    for v, p in found:
        if v not in vt or p not in pt: continue
        vid, (pid, desc) = vt[v], pt[p]
        entries[(bus, vid, pid)][drv].add(osname)
        entries[(bus, vid, pid)]["@desc"] = entries[(bus, vid, pid)].get("@desc") or f"{vn.get(v, v)} {desc}"

def add_hex_tables(osname, drv, bus, src, entries):
    # FreeBSD Intel drivers: { 0x8086, 0x095a, ... } or PCI_PRODUCT defines local to the driver
    if drv == "mwl":
        for m in re.finditer(r"\{\s*0x11ab\s*,\s*(0x[0-9a-fA-F]{4})", src):
            entries[("pci", 0x11ab, int(m.group(1), 16))][drv].add(osname)
    if drv == "ath" and "_DEV_ATH_DEVID_H_" in src:
        for m in re.finditer(r"#define\s+(\w+_DEVID\w*)\s+(0x[0-9a-fA-F]{4})\b", src):
            if "VENDOR" in m.group(1): continue
            k = ("pci", 0x168c, int(m.group(2), 16))
            entries[k][drv].add(osname); entries[k].setdefault("@desc", "Atheros " + m.group(1).replace("_DEVID", "").replace("_", " "))
    if drv in ("iwm", "iwn", "iwx", "wpi", "ipw", "iwi"):
        for m in re.finditer(r"#define\s+(?:PCI_PRODUCT_INTEL_\w+|IWX?M?_PCI_\w+|\w+_DEVICE_\w+)\s+(0x[0-9a-fA-F]{4})\b", src):
            key = ("pci", 0x8086, int(m.group(1), 16))
            entries[key][drv].add(osname)
        for m in re.finditer(r"\{\s*0x8086\s*,\s*(0x[0-9a-fA-F]{4})", src):
            entries[("pci", 0x8086, int(m.group(1), 16))][drv].add(osname)

LKPI_VENDORS = {"PCI_VENDOR_ID_REALTEK": 0x10ec, "PCI_VENDOR_ID_MEDIATEK": 0x14c3, "PCI_VENDOR_ID_QCOM": 0x17cb,
                "PCI_VENDOR_ID_ATHEROS": 0x168c, "PCI_VENDOR_ID_INTEL": 0x8086, "PCI_VENDOR_ID_AMD": 0x1022,
                "ATHEROS": 0x168c, "QCOM": 0x17cb, "MEDIATEK": 0x14c3, "REALTEK": 0x10ec,
                "RTW_USB_VENDOR_ID_REALTEK": 0x0bda, "RTW_USB_VENDOR_ID_EDIMAX": 0x7392}

def linuxkpi(base, entries):
    c = f"{base}/sys/contrib/dev"
    if not os.path.isdir(c): return
    for top, drv in (("iwlwifi", "iwlwifi"), ("rtw88", "rtw88"), ("rtw89", "rtw89"), ("mediatek/mt76", "mt76"),
                     ("athk/ath10k", "ath10k"), ("athk/ath11k", "ath11k"), ("athk/ath12k", "ath12k")):
        d = f"{c}/{top}"
        if not os.path.isdir(d): continue
        defs, srcs = {}, []
        for dp, _, fs in os.walk(d):
            for fn in fs:
                if fn.endswith((".c", ".h")):
                    s = read(os.path.join(dp, fn)); srcs.append((dp, fn, s))
                    for m in re.finditer(r"#define\s+(\w+)\s+\(?\s*(0x[0-9a-fA-F]+)\s*\)?", s): defs[m.group(1)] = int(m.group(2), 16)
        def val(x):
            x = x.strip()
            if x in LKPI_VENDORS: return LKPI_VENDORS[x]
            if x in defs: return defs[x]
            try: return int(x, 0)
            except ValueError: return None
        for dp, fn, s in srcs:
            chip = re.sub(r"\.c$", "", fn)
            for m in re.finditer(r"IWL_PCI_DEVICE\(\s*(0x[0-9a-fA-F]+)", s):
                k = ("pci", 0x8086, int(m.group(1), 16)); entries[k][drv].add("freebsd")
            for m in re.finditer(r"\bPCI_DEVICE\(\s*(\w+)\s*,\s*(\w+)\s*\)", s):
                v, p = val(m.group(1)), val(m.group(2))
                if v and p is not None:
                    k = ("pci", v, p); entries[k][drv].add("freebsd"); entries[k].setdefault("@desc", f"{chip}")
            for m in re.finditer(r"\bPCI_VDEVICE\(\s*(\w+)\s*,\s*(\w+)\s*\)", s):
                v, p = val(m.group(1)), val(m.group(2))
                if v and p is not None:
                    k = ("pci", v, p); entries[k][drv].add("freebsd"); entries[k].setdefault("@desc", f"{chip}")
            for m in re.finditer(r"\bUSB_DEVICE(?:_AND_INTERFACE_INFO|_INTERFACE_CLASS)?\(\s*(\w+)\s*,\s*(\w+)", s):
                v, p = val(m.group(1)), val(m.group(2))
                if v and p is not None:
                    k = ("usb", v, p); entries[k][drv].add("freebsd"); entries[k].setdefault("@desc", f"{chip}")

def more(entries):
    """The database as it is, and what our own drivers know besides."""
    for l in open(f"{ROOT}/rootfs/usr/share/misc/wlandevs"):
        f = l.rstrip("\n").split("\t")
        if l[0] == "#" or len(f) < 5: continue
        v, p = (int(x, 16) for x in f[1].split(":")); e = entries[f[0], v, p]
        e[f[2]].update(f[3].split(",")); e.setdefault("@desc", f[4] if f[4] not in ("pci", "usb") else "")
    name = lambda v, p: CHIPS.get((v, p)) or f"{VENDORS.get(v, 'Wireless')} {p:04x}"
    for l in open(f"{ROOT}/build/kmods/modules.wlan"):
        f = l.split()
        if len(f) < 3: continue
        v, p = (int(x, 16) for x in f[1].split(":")); e = entries[f[0], v, p]
        if not e[f[2]]: e[f[2]].add("linux")
        if not e.get("@desc"): e["@desc"] = name(v, p)
    # the tables of our own copies of OpenBSD's drivers
    for bus in ("pci", "usb"):
        ids = dict(re.findall(r"#define\s+(%s_(?:VENDOR|PRODUCT)_\w+)\s+(0x[0-9a-fA-F]+)" % bus.upper(), read(f"{ROOT}/kernel/compat/bsd/dev/{bus}/{bus}devs.h")))
        ids = {k.split("_", 1)[1]: int(x, 16) for k, x in ids.items()}
        for fn in sorted(os.listdir(f"{ROOT}/kernel/compat/bsd/dev/{bus}")):
            src = read(f"{ROOT}/kernel/compat/bsd/dev/{bus}/{fn}")
            if fn == "if_ath_pci.c": src += read(f"{ROOT}/kernel/compat/bsd/dev/ic/ar5xxx.c")
            if not (fn.startswith("if_") and fn.endswith(".c") and "net80211/ieee80211_var.h" in src): continue
            drv = "ural" if fn == "if_ral.c" else driver_of(fn)
            ids.update({k: int(x, 16) for k, x in re.findall(r"#define\s+%s_(PRODUCT_\w+)\s+(0x[0-9a-fA-F]+)" % bus.upper(), src)})
            found = [(ids.get("VENDOR_" + v), ids.get(f"PRODUCT_{v}_{q}")) for v, q in re.findall(r"\(\s*(\w+)\s*,\s*(\w+)", src)]
            found += [(ids.get("VENDOR_" + v), ids.get("PRODUCT_" + q)) for _, v, q in PAIR.findall(src)]
            found += [(ids.get("VENDOR_" + v), int(q, 16)) for v, q in re.findall(r"%s_VENDOR_(\w+)\s*,\s*(0x[0-9a-fA-F]{4})\b" % bus.upper(), src)]
            for v, q in found:
                if v is None or q is None: continue
                entries[bus, v, q][drv].add("openbsd")
                if not entries[bus, v, q].get("@desc"): entries[bus, v, q]["@desc"] = name(v, q)
    # { its numbers, those of a card with the same chip that a driver of OpenBSD knows }
    for bus, path in (("usb", "usb.c"), ("pci", "pci_machdep.c")):
        for m in re.finditer(r"\{\s*0x(\w{4}), 0x(\w{4}), 0x(\w{4}), 0x(\w{4})\s*\}", read(f"{ROOT}/kernel/compat/bsd/freetnu/{path}")):
            a, b, c, d = (int(x, 16) for x in m.groups()); like = entries.get((bus, c, d))
            if not like: continue
            for drv in [k for k, o in like.items() if not k.startswith("@") and "openbsd" in o]: entries[bus, a, b][drv].add("openbsd")
            if not entries[bus, a, b].get("@desc"): entries[bus, a, b]["@desc"] = f"{name(a, b)}, as {like.get('@desc') or f'{c:04x}:{d:04x}'}"

def main():
    if len(sys.argv) < 2: print(__doc__); return 2
    src = sys.argv[1]
    entries = defaultdict(lambda: defaultdict(set))
    if src == "--more": more(entries)
    for osname in ("openbsd", "netbsd", "freebsd"):
        if os.path.isdir(f"{src}/{osname}"): bsd_native(osname, f"{src}/{osname}", entries)
    linuxkpi(f"{src}/freebsd", entries)
    for bus, v, p, drv, desc in LINUX:
        entries[bus, v, p][drv].add("linux")
        entries[bus, v, p].setdefault("@desc", desc)
    entries["pci", 0x168c, 0x001d]["ath"].add("openbsd"); entries["pci", 0x168c, 0x001d]["@desc"] = "Atheros AR2417"     # (ar5xxx.c)
    # (freetnu/if_rse.c, ours; of the last number only the revision 10)
    for p, n in ((0x8171, "RTL8191SEvA"), (0x8172, "RTL8191SEvB"), (0x8173, "RTL8192SE"), (0x8174, "RTL8192SE")):
        entries["pci", 0x10ec, p]["rse"].add("openbsd"); entries["pci", 0x10ec, p]["@desc"] = "Realtek " + n
    # numbers that our copies of OpenBSD's drivers know besides its own (dev/pci/if_iwm.c, if_iwx.c)
    for drv, products in {"iwm": (0x24f5, 0x24f6, 0x271b, 0x271c, 0x30dc), "iwx": (0x2729, 0x4d40, 0xa840)}.items():
        for p in products: entries[("pci", 0x8086, p)][drv].add("openbsd")
    # bwi only silences the first; the second is a BCM43142 nearly everywhere (if_bwfm_pci.c)
    for p, drv in ((0x4331, "bwi"), (0x4365, "bwfm")): entries["pci", 0x14e4, p].pop(drv, None); entries["pci", 0x14e4, p].pop("@desc", None)
    for n, (what, fam, cards) in NONE.items():
        DRIVERS[n] = (what, "", fam)
        for bus, v, p, desc in cards:
            entries[bus, v, p][n].add("linux"); entries[bus, v, p]["@desc"] = entries[bus, v, p].get("@desc") or desc
    names = sorted(DRIVERS)
    idx = {n: i for i, n in enumerate(names)}
    rows = []
    for (bus, v, p), m in sorted(entries.items()):
        desc = m.get("@desc", "")
        for drv, oses in sorted((k, x) for k, x in m.items() if not k.startswith("@")):
            if drv not in idx: continue
            rows.append((bus, v, p, drv, sorted(oses), desc))
    # what runs on FreeTNU: OpenBSD's drivers know their own cards, an image those of its table
    mod = read(f"{ROOT}/kernel/src/drivers/wlan/mod.rs")
    ported = set(re.findall(r'"(\w+)"', re.search(r"PORTED: .*?= &\[(.*?)\];", mod, re.S)[1]))
    images = {tuple(l.split()[:3]) for l in open(f"{ROOT}/build/kmods/modules.wlan") if len(l.split()) >= 3}
    ours = lambda r: r[3] in ported and "openbsd" in r[4] or (r[0], f"{r[1]:04x}:{r[2]:04x}", r[3]) in images
    os.makedirs(f"{ROOT}/kernel/src/drivers/wlan", exist_ok=True)
    with open(f"{ROOT}/kernel/src/drivers/wlan/ids.rs", "w") as o:
        o.write("// @generated by tools/gen_wlandevs.py from the OpenBSD, NetBSD and FreeBSD\n")
        o.write("// driver match tables. Do not edit by hand.\n\n")
        o.write("/// (name, description, firmware package, vendor family)\n")
        o.write("pub static DRIVERS: &[(&str, &str, &str, &str)] = &[\n")
        for n in names: d, fw, fam = DRIVERS[n]; o.write(f"    ({n!r}, {d!r}, {fw!r}, {fam!r}),\n".replace("'", '"'))
        o.write("];\n\n/// OS bits: 1 = FreeBSD, 2 = OpenBSD, 4 = NetBSD, 8 = Linux\n")
        bits = lambda oses: sum({"freebsd": 1, "openbsd": 2, "netbsd": 4, "linux": 8}[x] for x in oses)
        for bus in ("pci", "usb", "sdio"):
            sel = [r for r in rows if r[0] == bus]
            o.write(f"/// (vendor, device, driver index, OS bits)\npub static {bus.upper()}: &[(u16, u16, u8, u8)] = &[\n")
            for _, v, p, drv, oses, _ in sel: o.write(f"    (0x{v:04x}, 0x{p:04x}, {idx[drv]}, {bits(oses)}),\n")
            o.write("];\n\n")
    os.makedirs(f"{ROOT}/rootfs/usr/share/misc", exist_ok=True)
    with open(f"{ROOT}/rootfs/usr/share/misc/wlandevs", "w") as o:
        o.write("# FreeTNU wireless device database (generated by tools/gen_wlandevs.py)\n")
        o.write("# bus vendor:device driver systems description, and `no` if FreeTNU cannot run it\n")
        for r in rows:
            bus, v, p, drv, oses, desc = r
            o.write(f"{bus}\t{v:04x}:{p:04x}\t{drv}\t{','.join(oses) or 'linux'}\t{desc}\t{'' if ours(r) else 'no'}".rstrip("\t") + "\n")
    print(sum(1 for r in rows if ours(r)), "of them", "run on FreeTNU")
    per = defaultdict(int)
    for r in rows: per[r[3]] += 1
    print(f"{len(rows)} device entries, {len(per)} drivers:", " ".join(f"{k}={per[k]}" for k in sorted(per)))
    missing = [n for n in names if n not in per]
    if missing: print("drivers without IDs found:", " ".join(missing))
    return 0

if __name__ == "__main__":
    sys.exit(main())
