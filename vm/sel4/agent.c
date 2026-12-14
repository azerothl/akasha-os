/* An offline, deterministic goal worker. This PD cannot create a task, mint
 * rights, touch the UART, or approve its own proposal. It holds no host keys. */
#include "job.h"

microkit_msginfo protected(microkit_channel ch, microkit_msginfo input)
{
    if (ch != 0 || microkit_msginfo_get_count(input) != 1)
        return message(INVALID, 0);
    word op = microkit_msginfo_get_label(input);
    word id = microkit_mr_get(0);
    if (op == TRY_AUTO) {
        /* Negative-control path: the ledger decides based on the physical
         * channel, not a requester name or a role supplied in a message. */
        return message(request(TO_LEDGER, APPROVE, 1, 0), 0);
    }
    if (op != RUN) return message(AOS_BAD_OP, 0);

    microkit_msginfo rows = microkit_ppcall(TO_LEDGER, message(FETCH, 1));
    word n = microkit_msginfo_get_count(rows);
    if (microkit_msginfo_get_label(rows) != AOS_OK || !n || n > ROWS)
        return message(UNAVAILABLE, 0);

    word due = 0, received = 0, misses = 0;
    for (unsigned i = 0; i < n; i++) {
        word pair = microkit_mr_get(i);
        word expected = pair >> 32;
        word actual = (uint32_t)pair;
        due += expected;
        received += actual;
        if (actual != expected) misses |= 1ul << i;
    }
    microkit_mr_set(0, id);
#ifdef AOS_TEST_WRONG_TOTAL
    due++; /* Separate negative-control image only, never the default. */
#endif
    microkit_mr_set(1, due);
    microkit_mr_set(2, received);
    microkit_mr_set(3, misses);
    word result = request(TO_LEDGER, PROPOSE, 4, 0);
    if (result != AOS_OK) return message(result, 0);

    /* A completed calculation is not a committed report. Read back the job
     * from the independent service before acknowledging a pending result. */
    if (request(TO_LEDGER, STATUS, 0, 6) != AOS_OK ||
        microkit_mr_get(0) != id || microkit_mr_get(1) != PENDING ||
        microkit_mr_get(2) != n || microkit_mr_get(3) != due ||
        microkit_mr_get(4) != received || microkit_mr_get(5) != misses)
        return message(MISMATCH, 0);
    return message(AOS_OK, 0);
}

void init(void) {}
void notified(microkit_channel ch) { (void)ch; }
