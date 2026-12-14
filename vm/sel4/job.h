/* Private wire format for agent.system. Distinct from the host's network API.
 * Every IPC returns status as the label. Never consume a stale MR on error. */
#pragma once
#include <stdint.h>
#include <microkit.h>
#include "abi.h"

typedef seL4_Word word;

enum { TO_AGENT = 0, TO_LEDGER = 1, UART_IRQ = 2 };
enum { FROM_OPERATOR = 1, FROM_AGENT = 2 };
enum {
    CREATE = 20, RUN, FETCH, PROPOSE, STATUS, APPROVE, DECLINE, REVOKE_WRITE,
    REPORT, HISTORY, TRY_AUTO,
};
enum { BUSY = 10, STALE, MISMATCH, EMPTY, INVALID, UNAVAILABLE };
enum { IDLE, RUNNING, PENDING, COMMITTED, DECLINED, FAILED, REVOKED, REFUSED };
enum { ROWS = 8, MAX_VALUE = 999999, HISTORY_SIZE = 8 };

/* CREATE: n pairs of expected:received, one word per pair.
 * FETCH(id): the same vector of pairs. PROPOSE(id, expected, received, misses):
 * misses is a bitset of unequal rows, including offsetting discrepancies.
 * STATUS / REPORT: id, phase, rows, expected, received, misses.
 * HISTORY(offset, newest first): id, phase. */
static inline microkit_msginfo message(word code, word count)
{
    return microkit_msginfo_new(code, count);
}

static inline word request(unsigned channel, word op, word count, word expected)
{
    microkit_msginfo r = microkit_ppcall(channel, message(op, count));
    word code = microkit_msginfo_get_label(r);
    return microkit_msginfo_get_count(r) == (code == AOS_OK ? expected : 0)
        ? code : UNAVAILABLE;
}
