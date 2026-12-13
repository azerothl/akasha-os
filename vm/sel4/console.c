/* QEMU virt PL011, port 0. Only this protection domain owns serial MMIO.
 * One complete ASCII line is one request; reject bad lines as a whole. */
#include "job.h"

uintptr_t uart_base;
#define REG(offset) (*(volatile uint32_t *)(uart_base + (offset)))
enum { DATA = 0, FLAGS = 0x18, LCR = 0x2c, CTRL = 0x30, MASK = 0x38, CLEAR = 0x44 };
enum { RX_EMPTY = 1 << 4, TX_FULL = 1 << 5, RX_IRQ = 1 << 4, RT_IRQ = 1 << 6 };
static char line[128];
static unsigned used;
static int bad, was_cr;

static void put(char c)
{
    while (REG(FLAGS) & TX_FULL) {}
    REG(DATA) = (unsigned char)c;
}

static void out(const char *s)
{
    while (*s) {
        if (*s == '\n') put('\r');
        put(*s++);
    }
}

static void number(word n)
{
    if (n >= 10) number(n / 10);
    put('0' + n % 10);
}

static const char *phase(word p)
{
    switch (p) {
    case IDLE: return "idle";
    case RUNNING: return "running";
    case PENDING: return "awaiting-approval";
    case COMMITTED: return "committed";
    case DECLINED: return "declined";
    case FAILED: return "failed";
    case REFUSED: return "access-denied";
    case REVOKED: return "write-revoked";
    default: return "unknown";
    }
}

static int ok(word code)
{
    switch (code) {
    case AOS_OK: return 1;
    case BUSY: out("BUSY: approve or decline the pending job first.\n"); break;
    case STALE: out("STALE: no matching pending job.\n"); break;
    case EMPTY: out("EMPTY: no approved report.\n"); break;
    case MISMATCH: out("FAILED: result verification failed.\n"); break;
    case AOS_DENIED: out("DENIED: no write authority. Report unchanged.\n"); break;
    default: out("ERROR: request failed. Check status.\n");
    }
    return 0;
}

static void describe(word op)
{
    if (!ok(request(TO_LEDGER, op, 0, 6))) return;
    word id = microkit_mr_get(0), state = microkit_mr_get(1);
    word n = microkit_mr_get(2), a = microkit_mr_get(3), b = microkit_mr_get(4);
    word misses = microkit_mr_get(5);
    out(op == REPORT ? "REPORT " : "JOB ");
    number(id); put(' '); out(phase(state)); out("\n");
    if (state != PENDING && state != COMMITTED) return;
    out("rows="); number(n); out(" expected="); number(a); out(" received="); number(b);
    out(" net=");
    if (a > b) { put('-'); number(a - b); }
    else number(b - a);
    out("\n");
    if (misses) {
        out("Review rows:");
        for (unsigned i = 0; i < n; i++)
            if (misses & (1ul << i)) { put(' '); number(i + 1); }
        out("\n");
    } else out("All rows match.\n");
    if (state == PENDING) {
        out("Verified. To keep in RAM: approve "); number(id);
        out(" | otherwise: decline "); number(id); out("\n");
    }
}

static int match(const char *p, const char *keyword)
{
    while (*keyword) if (*p++ != *keyword++) return 0;
    return *p == 0;
}

static int decimal(const char **p, word max, word *v)
{
    const char *start = *p;
    *v = 0;
    while (**p >= '0' && **p <= '9') {
        *v = *v * 10 + *(*p)++ - '0';
        if (*v > max) return 0;
    }
    return *p != start;
}

static void help(void)
{
    out("goal 100:80 40:40   compare expected:received (1-8 integer pairs)\n"
        "status | approve ID | decline ID | report | audit\n"
        "auto ID   let the agent request commit (denied by policy)\n"
        "revoke    disable report writes until reboot | help\n");
}

static void command(void)
{
    char *start = line;
    while (*start == ' ') start++;
    char *p = start;
    while (*p && *p != ' ') p++;
    if (*p) *p++ = 0;
    while (*p == ' ') p++;
    const char *args = p;
    if (!*start) return;
    if (match(start, "goal")) {
        unsigned n = 0;
        while (*args) {
            word a, b;
            if (n == ROWS || !decimal(&args, MAX_VALUE, &a) || *args != ':') goto invalid;
            args++;
            if (!decimal(&args, MAX_VALUE, &b) || (*args && *args != ' ')) goto invalid;
            microkit_mr_set(n++, a << 32 | b);
            while (*args == ' ') args++;
        }
        if (!n) goto invalid;
        if (!ok(request(TO_LEDGER, CREATE, n, 1))) return;
        out("PLAN: read rows -> reconcile -> verify -> wait for approval\n");
        if (ok(request(TO_AGENT, RUN, 1, 0))) describe(STATUS);
    } else if (match(start, "approve") || match(start, "decline") || match(start, "auto")) {
        word id;
        if (!decimal(&args, UINT32_MAX, &id) || !id || *args) goto invalid;
        microkit_mr_set(0, id);
        word op = match(start, "approve") ? APPROVE : match(start, "auto") ? TRY_AUTO : DECLINE;
        if (ok(request(op == TRY_AUTO ? TO_AGENT : TO_LEDGER, op, 1, 0))) describe(STATUS);
    } else if (*args) goto invalid;
    else if (match(start, "help")) help();
    else if (match(start, "report")) describe(REPORT);
    else if (match(start, "status")) describe(STATUS);
    else if (match(start, "revoke")) {
        if (ok(request(TO_LEDGER, REVOKE_WRITE, 0, 0)))
            out("REVOKED: writes disabled until reboot.\n");
    } else if (match(start, "audit")) {
        out("AUDIT: newest first\n");
        for (unsigned i = 0; i < HISTORY_SIZE; i++) {
            microkit_mr_set(0, i);
            word code = request(TO_LEDGER, HISTORY, 1, 2);
            if (code == EMPTY || !ok(code)) break;
            number(microkit_mr_get(0)); put(' '); out(phase(microkit_mr_get(1))); out("\n");
        }
    } else goto invalid;
    return;
invalid:
    out("INVALID: try help. Values must be 0..999999.\n");
}

static void consume(uint32_t data)
{
    if (data & 0xf00) bad = 1;
    char c = data & 0xff;
    if (was_cr && c == '\n') { was_cr = 0; return; }
    was_cr = c == '\r';
    if (c == '\n' || c == '\r') {
        out("\n");
        line[used] = 0;
        if (bad) out("INVALID: line too long or non-ASCII input.\n");
        else command();
        used = 0;
        bad = 0;
        out("aos> ");
    } else if (!bad && (c == '\b' || c == 127)) {
        if (used) { used--; out("\b \b"); }
    } else if (!bad && used < sizeof(line) - 1 && c >= 32 && c <= 126) {
        line[used++] = c;
        put(c);
    } else bad = 1;
}

void init(void)
{
    REG(CTRL) = 0;
    REG(MASK) = 0;
    REG(CLEAR) = 0x7ff;
    REG(LCR) = 3 << 5; /* 8N1, non-FIFO RX so each character raises IRQ 33. */
    REG(CTRL) = (1 << 9) | (1 << 8) | 1;
    REG(MASK) = RX_IRQ | RT_IRQ;
    microkit_irq_ack(UART_IRQ);
    out("\nAkasha OS | seL4 | offline agent | volatile session\n");
    help();
    out("aos> ");
}

void notified(microkit_channel ch)
{
    if (ch != UART_IRQ) return;
    REG(CLEAR) = RX_IRQ | RT_IRQ;
    while (!(REG(FLAGS) & RX_EMPTY)) consume(REG(DATA));
    microkit_irq_ack(UART_IRQ);
}
