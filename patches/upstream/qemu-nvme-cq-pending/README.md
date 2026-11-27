# QEMU: NVMe INTx stays asserted after a controller reset with unread completions

**For:** QEMU (`hw/nvme/ctrl.c`), found in 11.1.1 by seOS ADR-48. The maintainer sends it; seOS works around it in its driver.

## What happens

1. A driver using pin-based interrupts (INTx) has an I/O completion queue with completions it has not read: `cq->head != cq->tail`, so `n->cq_pending` is 1 and bit 0 of `n->irq_status` is set.
2. The driver dies (our case: the driver process crashed while commands were in flight). The next driver resets the controller (`CC.EN` 1 → 0), as the specification allows without deleting the queues first.
3. `nvme_ctrl_reset` frees the queues (`nvme_free_sq`, `nvme_free_cq`). Neither decrements `cq_pending` nor clears `irq_status`. The reset also writes `INTMS` to 0.
4. `nvme_irq_deassert` clears the `irq_status` bit only when `!n->cq_pending`. Every later post/drain cycle is balanced, so `cq_pending` never returns to 0: the INTx line stays asserted until QEMU exits.

`nvme_del_cq` (the Delete I/O CQ command) does the bookkeeping: `if (cq->irq_enabled && cq->tail != cq->head) n->cq_pending--;`. The reset path does not.

## Seen as

An interrupt storm on the line from the first reset onwards (seOS: `pci: interrupt storm on line 37`), on a line shared with a virtio-net card.

## Suggested fix

In `nvme_ctrl_reset`, after freeing the queues: `n->cq_pending = 0; n->irq_status = 0; nvme_irq_check(n);`. Alternatively, decrement in `nvme_free_cq` as `nvme_del_cq` does.

A related point: the CQ head doorbell's decrement (`nvme_process_db`, `nvme_cq_notifier`) is not guarded by whether the queue was non-empty. A head write that changes nothing, on an empty queue, makes `cq_pending` negative.

## Workaround in seOS

Before resetting, a restarted driver deletes the I/O queues the previous one left (Delete I/O SQ, then Delete I/O CQ: `nvme::Nvme::release`).
