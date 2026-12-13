/* Single-writer volatile job service. Neither callers nor their input can
 * choose the CapStore holder/object or the incoming Microkit channel. */
#include "job.h"

struct receipt {
    word id, phase, count, due, received, misses;
};
static struct receipt job, report;
static word pairs[ROWS], read_cap, write_cap;
static struct { word id, phase; } history[HISTORY_SIZE];
static unsigned head, retained;

static void record(word id, word phase)
{
    history[head].id = id;
    history[head].phase = phase;
    head = (head + 1) % HISTORY_SIZE;
    if (retained < HISTORY_SIZE) retained++;
}

static void transition(word phase)
{
    job.phase = phase;
    record(job.id, phase);
}

static microkit_msginfo describe(const struct receipt *r)
{
    microkit_mr_set(0, r->id);
    microkit_mr_set(1, r->phase);
    microkit_mr_set(2, r->count);
    microkit_mr_set(3, r->due);
    microkit_mr_set(4, r->received);
    microkit_mr_set(5, r->misses);
    return message(AOS_OK, 6);
}

/* The bus ABI returns status and id in MR0..1, not the label. */
static word capability(word op, word id, word right)
{
    static const char input[AOS_OBJ_BYTES] = "ram:/tasks/input";
    static const char output[AOS_OBJ_BYTES] = "ram:/tasks/report";
    const char *object = right == AOS_READ ? input : output;
    unsigned start = op == AOS_OP_CHECK ? 3 : 2;
    microkit_mr_set(0, right == AOS_READ ? 1 : 2);
    microkit_mr_set(1, op == AOS_OP_MINT ? right : id);
    if (op == AOS_OP_CHECK) microkit_mr_set(2, right);
    if (op != AOS_OP_REVOKE) {
        for (unsigned i = 0; i < AOS_OBJ_WORDS; i++) {
            word w = 0;
            for (unsigned j = 0; j < 8; j++)
                w |= (word)object[i * 8 + j] << (8 * j);
            microkit_mr_set(start + i, w);
        }
    }
    word n = op == AOS_OP_REVOKE ? 2 : start + AOS_OBJ_WORDS;
    microkit_msginfo reply = microkit_ppcall(CH_BUS, message(op, n));
    if (microkit_msginfo_get_count(reply) != 2 || microkit_msginfo_get_label(reply) ||
        microkit_mr_get(0) != AOS_OK) return 0;
    word granted = microkit_mr_get(1);
    return op == AOS_OP_MINT || granted == id ? granted : 0;
}

static microkit_msginfo create(word n)
{
    if (!n || n > ROWS) return message(INVALID, 0);
    if (job.phase == RUNNING || job.phase == PENDING) return message(BUSY, 0);
    if (job.id == UINT32_MAX || !read_cap || !write_cap)
        return message(UNAVAILABLE, 0);
    for (unsigned i = 0; i < n; i++) {
        word pair = microkit_mr_get(i);
        if ((pair >> 32) > MAX_VALUE || (uint32_t)pair > MAX_VALUE)
            return message(INVALID, 0);
    }
    for (unsigned i = 0; i < n; i++) pairs[i] = microkit_mr_get(i);
    job.id++;
    job.count = n;
    job.due = job.received = job.misses = 0;
    transition(RUNNING);
    microkit_mr_set(0, job.id);
    return message(AOS_OK, 1);
}

static microkit_msginfo propose(void)
{
    if (job.phase != RUNNING || microkit_mr_get(0) != job.id)
        return message(STALE, 0);
    /* Reconcile independently against the operator snapshot. Do not trust
     * equality of grand totals: individual discrepancies can offset. */
    word due = microkit_mr_get(1), paid = microkit_mr_get(2);
    word mask = microkit_mr_get(3);
    for (unsigned i = 0; i < job.count; i++) {
        word a = pairs[i] >> 32, b = (uint32_t)pairs[i];
        if (due < a || paid < b) goto mismatch;
        due -= a;
        paid -= b;
        if (a != b) mask ^= 1ul << i;
    }
    if (due || paid || mask) goto mismatch;
    job.due = microkit_mr_get(1);
    job.received = microkit_mr_get(2);
    job.misses = microkit_mr_get(3);
    transition(PENDING);
    return message(AOS_OK, 0);
mismatch:
    transition(FAILED);
    return message(MISMATCH, 0);
}

microkit_msginfo protected(microkit_channel ch, microkit_msginfo input)
{
    word op = microkit_msginfo_get_label(input);
    word n = microkit_msginfo_get_count(input);
    if (!n && op == STATUS && (ch == FROM_OPERATOR || ch == FROM_AGENT))
        return describe(&job);
    if (ch == FROM_AGENT) {
        if (op == FETCH && n == 1) {
            if (job.phase != RUNNING || microkit_mr_get(0) != job.id)
                return message(STALE, 0);
            if (!capability(AOS_OP_CHECK, read_cap, AOS_READ)) {
                transition(FAILED);
                return message(AOS_DENIED, 0);
            }
            for (unsigned i = 0; i < job.count; i++) microkit_mr_set(i, pairs[i]);
            return message(AOS_OK, job.count);
        }
        if (op == PROPOSE && n == 4) return propose();
        record(job.id, REFUSED);
        return message(AOS_DENIED, 0);
    }
    if (ch != FROM_OPERATOR) return message(AOS_DENIED, 0);
    if (op == CREATE) return create(n);
    if (op == REPORT && !n)
        return report.id ? describe(&report) : message(EMPTY, 0);
    if (op == HISTORY && n == 1) {
        word offset = microkit_mr_get(0);
        if (offset >= retained) return message(EMPTY, 0);
        unsigned i = (head + HISTORY_SIZE - 1 - offset) % HISTORY_SIZE;
        microkit_mr_set(0, history[i].id);
        microkit_mr_set(1, history[i].phase);
        return message(AOS_OK, 2);
    }
    if (op == REVOKE_WRITE && !n) {
        if (!capability(AOS_OP_REVOKE, write_cap, AOS_WRITE))
            return message(AOS_DENIED, 0);
        record(job.id, REVOKED);
        return message(AOS_OK, 0);
    }
    if ((op == DECLINE || op == APPROVE) && n == 1) {
        if (microkit_mr_get(0) != job.id ||
            (job.phase != PENDING && !(op == DECLINE && job.phase == RUNNING)))
            return message(STALE, 0);
        if (op == DECLINE) {
            transition(DECLINED);
            return message(AOS_OK, 0);
        }
        /* Check again at commit, never cache a permission across decisions. */
        if (!capability(AOS_OP_CHECK, write_cap, AOS_WRITE)) {
            record(job.id, REFUSED);
            return message(AOS_DENIED, 0);
        }
        transition(COMMITTED);
        __builtin_memcpy_inline(&report, &job, sizeof(job));
        return message(AOS_OK, 0);
    }
    return message(INVALID, 0);
}

void init(void)
{
    read_cap = capability(AOS_OP_MINT, 0, AOS_READ);
    write_cap = capability(AOS_OP_MINT, 0, AOS_WRITE);
}

void notified(microkit_channel ch) { (void)ch; }
