# VirtualBox support files

`seOS.nvram.gz`: the UEFI variable store the release OVA carries (`cargo xtask release`). VirtualBox made it: a VM imported from the OVA without it, booted once (the firmware creates its variables, boot entry included), powered off with the power button, then `VBoxManage modifynvram <vm> changevar --name=Timeout --filename=<two zero bytes>`. The only change is `Timeout` = 0: without it the firmware waits 5 s ("Start boot option") before booting, and Start to the login screen takes 6.6 s instead of 1.4 s (budget 5 s). Stored with `gzip -9 -n`.
