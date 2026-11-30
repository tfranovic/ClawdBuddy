// More than one account: `ac` entries, `ta`, the page drawn for an account,
// the ring of views and which page the board follows.
//   pio test -d firmware -e native -f test_accounts
#include <unity.h>
#include <string.h>
#include "accounts.h"

void setUp(void) {}
void tearDown(void) {}

static void test_parse_entries(void) {
    AcctEntry e[ACCT_MAX];
    TEST_ASSERT_EQUAL(2, acct_parse("palocal,45,120,28,4000|wawork,0,-1,61,2500", e, ACCT_MAX));
    TEST_ASSERT_EQUAL_CHAR('p', e[0].kind);
    TEST_ASSERT_EQUAL_CHAR('a', e[0].prov);
    TEST_ASSERT_EQUAL_STRING("local", e[0].label);
    TEST_ASSERT_TRUE(e[0].known);
    TEST_ASSERT_EQUAL(45, e[0].s);
    TEST_ASSERT_EQUAL(120, e[0].sr);
    TEST_ASSERT_EQUAL(28, e[0].w);
    TEST_ASSERT_EQUAL(4000, e[0].wr);
    TEST_ASSERT_EQUAL_CHAR('w', e[1].kind);
    TEST_ASSERT_EQUAL(-1, e[1].sr);
    TEST_ASSERT_EQUAL(61, e[1].w);

    // No reading yet; a spend-capped Codex-free entry; labels' characters.
    TEST_ASSERT_EQUAL(3, acct_parse("pawork,?,?,?,?|eaent,72,-1,-1,-1|poA.b_c-9,1,2,3,4", e, ACCT_MAX));
    TEST_ASSERT_FALSE(e[0].known);
    TEST_ASSERT_EQUAL(-1, e[0].s);
    TEST_ASSERT_EQUAL(-1, e[0].wr);
    TEST_ASSERT_TRUE(e[1].known);
    TEST_ASSERT_EQUAL(72, e[1].s);
    TEST_ASSERT_EQUAL_CHAR('o', e[2].prov);
    TEST_ASSERT_EQUAL_STRING("A.b_c-9", e[2].label);
    // Spaces around a label are forgiven.
    TEST_ASSERT_EQUAL(1, acct_parse("pa work,?,?,?,?", e, ACCT_MAX));
    TEST_ASSERT_EQUAL_STRING("work", e[0].label);

    // At most `max`.
    TEST_ASSERT_EQUAL(4, acct_parse("paa,1,1,1,1|pab,1,1,1,1|pac,1,1,1,1|pad,1,1,1,1|pae,1,1,1,1", e, ACCT_MAX));
    TEST_ASSERT_EQUAL_STRING("d", e[3].label);
}

static void test_a_bad_entry_drops_them_all(void) {
    AcctEntry e[ACCT_MAX];
    const char* bad[] = {
        "",
        "palocal,1,2,3",                // a number short
        "palocal,1,2,3,4,5",            // one too many
        "palocal,1,2,3,x",
        "palocal,1,,3,4",
        "xalocal,1,2,3,4",              // kind
        "pxlocal,1,2,3,4",              // provider
        "pa,1,2,3,4",                   // no label
        "patoolonglabel,1,2,3,4",       // nine characters
        "pa lo/cal,1,2,3,4",
        "palocal,1,2,3,4|",             // an empty entry
        "palocal,1,2,3,4|pawork",
    };
    for (unsigned i = 0; i < sizeof(bad) / sizeof(bad[0]); i++)
        TEST_ASSERT_EQUAL_MESSAGE(0, acct_parse(bad[i], e, ACCT_MAX), bad[i]);
    TEST_ASSERT_EQUAL(0, acct_parse(NULL, e, ACCT_MAX));
    // Out-of-range numbers: negatives are unknown, the rest capped.
    TEST_ASSERT_EQUAL(1, acct_parse("palocal,-7,-1,2000,99999999", e, ACCT_MAX));
    TEST_ASSERT_EQUAL(-1, e[0].s);
    TEST_ASSERT_EQUAL(999, e[0].w);
    TEST_ASSERT_EQUAL(999999, e[0].wr);
}

static void test_ta(void) {
    int8_t ta[ACCT_DESKS];
    TEST_ASSERT_EQUAL(4, acct_parse_ta("01-7", 3, ta, ACCT_DESKS));
    TEST_ASSERT_EQUAL(0, ta[0]);
    TEST_ASSERT_EQUAL(1, ta[1]);
    TEST_ASSERT_EQUAL(-1, ta[2]);
    TEST_ASSERT_EQUAL(-1, ta[3]);             // no entry 7
    TEST_ASSERT_EQUAL(2, acct_parse_ta("0000", 1, ta, 2));
    TEST_ASSERT_EQUAL(0, acct_parse_ta(NULL, 1, ta, 2));
}

static UsageData base(void) {
    UsageData d;
    memset(&d, 0, sizeof(d));
    d.session_pct = 45;
    d.session_reset_mins = 120;
    d.weekly_pct = 28;
    d.weekly_reset_mins = 4000;
    d.fable_pct = 10;
    d.resets_held = 2;
    d.time_pct = 40;
    strcpy(d.status, "limited");
    d.ac_count = (int8_t)acct_parse("palocal,45,120,28,4000|wawork,0,-1,61,2500|eaent,72,-1,-1,-1|pocodex,?,?,?,?",
                                    d.ac, ACCT_MAX);
    d.ai = 0;
    return d;
}

static void test_page_usage(void) {
    UsageData d = base(), p;
    // The shown account's page is the classic fields, untouched.
    acct_page_usage(&d, 0, &p);
    TEST_ASSERT_EQUAL_MEMORY(&d, &p, sizeof(d));
    // Without `ac` every page is.
    UsageData one = d;
    one.ac_count = 0;
    acct_page_usage(&one, 2, &p);
    TEST_ASSERT_EQUAL_MEMORY(&one, &p, sizeof(one));

    // Week only: the week in the first card.
    acct_page_usage(&d, 1, &p);
    TEST_ASSERT_TRUE(p.weekly_only);
    TEST_ASSERT_FALSE(p.enterprise);
    TEST_ASSERT_EQUAL_FLOAT(61, p.session_pct);
    TEST_ASSERT_EQUAL(2500, p.session_reset_mins);
    TEST_ASSERT_EQUAL(-1, p.fable_pct);          // no Fable strip off the shown page
    TEST_ASSERT_EQUAL(-1, p.resets_held);
    TEST_ASSERT_EQUAL_STRING("unknown", p.status);
    // Spend-capped: no period figures.
    acct_page_usage(&d, 2, &p);
    TEST_ASSERT_TRUE(p.enterprise);
    TEST_ASSERT_EQUAL_FLOAT(72, p.session_pct);
    TEST_ASSERT_EQUAL(-1, p.time_pct);
    // Codex, no reading yet.
    acct_page_usage(&d, 3, &p);
    TEST_ASSERT_TRUE(p.codex);
    TEST_ASSERT_FALSE(p.weekly_only);
    TEST_ASSERT_EQUAL_FLOAT(-1, p.session_pct);
    TEST_ASSERT_EQUAL_FLOAT(-1, p.weekly_pct);

    TEST_ASSERT_EQUAL(45, acct_main_pct(&d.ac[0]));
    TEST_ASSERT_EQUAL(61, acct_main_pct(&d.ac[1]));
    TEST_ASSERT_EQUAL(72, acct_main_pct(&d.ac[2]));
}

static void test_ring(void) {
    // Today: the meters and two offices.
    TEST_ASSERT_EQUAL(1, acct_ring_step(0, 1, 2, true));
    TEST_ASSERT_EQUAL(2, acct_ring_step(0, 1, 2, false));
    TEST_ASSERT_EQUAL(0, acct_ring_step(2, 1, 2, true));
    TEST_ASSERT_EQUAL(0, acct_ring_step(1, 1, 2, false));
    // Three pages, then an office, then back round.
    TEST_ASSERT_EQUAL(1, acct_ring_step(0, 3, 1, true));
    TEST_ASSERT_EQUAL(3, acct_ring_step(2, 3, 1, true));
    TEST_ASSERT_EQUAL(0, acct_ring_step(3, 3, 1, true));
    TEST_ASSERT_EQUAL(3, acct_ring_step(0, 3, 1, false));
    // Pages only (no office view).
    TEST_ASSERT_EQUAL(0, acct_ring_step(1, 2, 0, true));
    // One view: nowhere to go.
    TEST_ASSERT_EQUAL(0, acct_ring_step(0, 1, 0, true));
}

static void test_follow_and_pin(void) {
    AcctPages p;
    acct_pages_init(&p);
    TEST_ASSERT_EQUAL(1, p.pages);
    TEST_ASSERT_FALSE(acct_pages_set(&p, 0, 0, 0));       // no `ac`: page 0
    TEST_ASSERT_EQUAL(0, p.page);

    // The app shows account 1: so does the board.
    TEST_ASSERT_TRUE(acct_pages_set(&p, 3, 1, 1000));
    TEST_ASSERT_EQUAL(1, p.page);
    TEST_ASSERT_TRUE(acct_pages_set(&p, 3, 2, 2000));
    TEST_ASSERT_EQUAL(2, p.page);

    // A tap picks page 0 and holds it against `ai` for a minute.
    acct_pages_tap(&p, 0, 10000);
    TEST_ASSERT_EQUAL(0, p.page);
    TEST_ASSERT_FALSE(acct_pages_set(&p, 3, 1, 20000));
    TEST_ASSERT_EQUAL(0, p.page);
    TEST_ASSERT_FALSE(acct_pages_tick(&p, 10000 + ACCT_PIN_MS - 1));
    TEST_ASSERT_EQUAL(0, p.page);
    TEST_ASSERT_TRUE(acct_pages_tick(&p, 10000 + ACCT_PIN_MS));
    TEST_ASSERT_EQUAL(1, p.page);                          // back to `ai`
    TEST_ASSERT_FALSE(p.pinned);

    // A tap to an office pins without moving the page; a later tap renews it.
    acct_pages_tap(&p, -1, 100000);
    TEST_ASSERT_EQUAL(1, p.page);
    acct_pages_tap(&p, 2, 150000);
    TEST_ASSERT_FALSE(acct_pages_tick(&p, 100000 + ACCT_PIN_MS));
    TEST_ASSERT_EQUAL(2, p.page);
    TEST_ASSERT_TRUE(acct_pages_tick(&p, 150000 + ACCT_PIN_MS));
    TEST_ASSERT_EQUAL(1, p.page);

    // A pinned page that goes away: back to `ai`.
    acct_pages_tap(&p, 2, 300000);
    TEST_ASSERT_TRUE(acct_pages_set(&p, 2, 0, 301000));
    TEST_ASSERT_EQUAL(0, p.page);
    // `ac` stops: one page.
    acct_pages_set(&p, 0, 0, 302000);
    TEST_ASSERT_EQUAL(1, p.pages);
    TEST_ASSERT_EQUAL(0, p.page);
    // A bad `ai` reads 0.
    acct_pages_tick(&p, 400000);
    acct_pages_set(&p, 2, 7, 400000);
    TEST_ASSERT_EQUAL(0, p.page);
}

int main(int, char**) {
    UNITY_BEGIN();
    RUN_TEST(test_parse_entries);
    RUN_TEST(test_a_bad_entry_drops_them_all);
    RUN_TEST(test_ta);
    RUN_TEST(test_page_usage);
    RUN_TEST(test_ring);
    RUN_TEST(test_follow_and_pin);
    return UNITY_END();
}
