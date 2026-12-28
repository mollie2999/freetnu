# Networking

## Cable

A network card gets its address by itself (DHCP, and SLAAC for IPv6), also when
the cable or a USB adapter is plugged in later.

    ip addr             # the addresses
    ip route            # the way out
    ping example.org

Cards are named after their driver, as in the BSDs: `em0`, `re0`, `vtnet0`.

## Wi-Fi

On the desktop, click on the network in the panel. In a terminal:

| Command | |
|---|---|
| `wifi scan` | networks in range |
| `sudo wifi connect "NAME"` | join; asks for the password and saves it |
| `wifi` | the present connection |
| `sudo wifi forget "NAME"` | delete a saved one |
| `wifi hw` | which card, which driver, and what is wrong |

Open networks and those with a password work, with WPA2 and with WPA3 (which
some cards cannot do yet: `wifi` says so).

Networks of companies and universities, where one signs in with a name
(eduroam and others), need the package `wpa_supplicant`, which the desktop has:

    sudo wifi connect eduroam --identity you@university.example

It asks for the password, shows the certificate of the server, and from then on
accepts only that one. With the certificate that the university gives out it is
checked the first time as well:

    sudo wifi connect eduroam --identity you@university.example --ca /etc/ssl/university.pem --domain university.example

On the desktop, choose "WPA/WPA2 Enterprise" in the window of the network.
`man wifi` has the other ways to sign in (TTLS, certificates).

Phones that share their connection over USB work like a network card.

## Modem for the mobile network

Many laptops for companies have an LTE or 5G modem inside (Dell DW5821e, Huawei
ME906s, Sierra EM7455 and others that speak MBIM). It connects when it is told
to, and then at every start:

    sudo wwan pin 1234          # if the card has a PIN
    sudo wwan on internet       # the access point, which the operator says
    wwan                        # how it is
    sudo wwan off

A cable or Wi-Fi is used first while there is one. Abroad it stays off until
`sudo wwan roaming yes`.

## A fixed address

Write `/etc/network.conf`:

    static em0 192.168.1.10/24 192.168.1.1
    dns 192.168.1.1
    dhcp no

The first line has the card, the address with its prefix, and the router.
`dhcp no` keeps other cards from asking for an address. Then:

    sudo bootctl restart network

The name of the computer is in `/etc/hostname`, names of others in `/etc/hosts`.

## Firewall

The firewall filters what arrives at this computer. It is off on the desktop
until you turn it on, and on after an installation of the server edition.

    sudo tnufw allow ssh
    sudo tnufw allow 5432/tcp from 192.168.1.0/24
    sudo tnufw enable
    sudo tnufw status

After `enable`, everything that is not allowed is dropped. Answers to your own
connections always pass. `tnufw` keeps an SSH session you are working in from
locking itself out. More in `tnufw(8)`.

## From one computer to another

    ssh anna@server             # needs: tpkg install openssh
    scp report.pdf anna@server:
    rsync -a photos/ anna@server:photos/

To let others in: `sudo tnu-setup role add ssh`. For shared folders in a local
network see the role `files` in [Servers](09-servers.md).

## Names in .local

Small computers, printers and network disks tell their names on the network
themselves (multicast DNS, "Bonjour"). To use such names in every program:

    sudo tpkg install localdns
    ssh pi@raspberrypi.local

For this computer to tell its own name, `sudo tpkg install avahi` and
`sudo bootctl enable --now avahi`.

## Bluetooth

On the desktop, use the Bluetooth symbol in the panel. In a terminal:

    bluetooth scan
    bluetooth pair "NAME OF THE DEVICE"

Keyboards, mice, headphones and headsets with their microphone work. The buttons
of headphones (play, next, volume) are keys like those of a keyboard.

Files go to a phone, and come from one:

    bluetooth send "NAME OF THE PHONE" photo.jpg song.mp3
    bluetooth receive ~/Downloads

Pair the phone first. `receive` takes what paired devices send until Ctrl-C ends
it. On the desktop, sending is in the menu of a file and of the Bluetooth symbol,
and a file that arrives is asked about.
