# ADR-28: Idle CPU on VirtualBox: a 10 ms kernel tick, and the budget on seOS's share

**Status:** Accepted.

## Context
README budget: the Mac's CPU while the VM idles at the desktop ≤ 2 % of one core. Measured on the reference M1 with VirtualBox 7.2.22, the OVA at 1920 × 1080:

| | Host CPU of the VM's process |
|---|---|
| seL4's default 2 ms tick | 8.2 % |
| 10 ms tick, login screen or desktop | 4.9-5.0 % |
| 10 ms tick, 1280 × 720 | 3.4 % |

VirtualBox's own counters (`VBoxManage debugvm statistics`, `info timers`) show where it goes:
- **The kernel tick.** seL4 (non-MCS) wakes every tick; each tick costs four VM exits (the timer, two system-register accesses, the halt). At 2 ms that was about 1,800 exits a second.
- **VirtualBox's ramfb device** redraws the whole framebuffer every 20 ms (its "Ramfb Refresh" timer), changed or not: 8 MB, 50 times a second, at 1920 × 1080. About 2.5 % at that size, 1.1 % at 1280 × 720. The guest cannot stop it.
- **VirtualBox's own floor** (its halt loop, CPU-load timer): about 1.4 %.

So 2 % cannot be reached at 1920 × 1080 on VirtualBox's ramfb, even with no tick at all.

## Decision
- Kernel tick 10 ms (`KernelTimerTickMS 10`), one tick per time slice (`KernelTimeSlice 1`), so round-robin stays at 10 ms. One-shot timers (ADR-17 patch 5) fire on ticks, so they now have 10 ms steps. *ADR-47: the MCS kernel has no periodic tick; timers fire when due, and round-robin stays 10 ms (scheduling contexts).*
- **The 2 % budget applies to seOS's share**: the time its virtual CPU runs, which is VirtualBox's counter `/TM/CPU/00/cNsExecuting` (seOS's code and the exits it causes). `vbox-test <ova>` measures it over 30 s at the login screen and at the desktop, and fails above 2 %. It also prints the whole process's CPU, for the record.
- The release notes state the whole figure (about 5 %) and why.
- The screen stays 1920 × 1080.

## Rejected alternatives
- **Raising the budget to 5 %:** it would hide where the CPU goes, and leave seOS no margin.
- **1280 × 720 by default:** still 3.4 %, and reverses the earlier decision.
- **A tickless kernel (seL4 MCS):** a large change during code freeze, and still about 3.9 % because of VirtualBox's part.

## Consequences
- Measured: seOS's share 0.25 % (login screen), 0.32 % (desktop); the whole VM 5.0 %.
- All speed budgets still hold with the 10 ms tick (`bench`: key to screen 0.65 ms, opening an application 11 ms, spawn and exit 0.28 ms).
- Sleeps and `ui`'s timers (key repeat, the clock) round up to 10 ms.
- A future display device with change notification (for example VMSVGA, if VirtualBox ARM supports it) or Guest Additions could remove VirtualBox's ramfb cost.

## Effect on simplicity, resources and speed
Two kernel options. Idle CPU of the whole VM down from 8.2 % to 5.0 %.
