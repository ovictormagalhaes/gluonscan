//! Contract-based test: a Kamino obligation joined with reserves/metrics + on-chain mint decimals.
//! Amounts and USD come from the newest point of the obligation's `metrics/history`; the account
//! `state` (collateral shares, debt and values frozen at the last transaction) only gates it.

use std::sync::Arc;

use async_trait::async_trait;
use base64::Engine;
use gluonscan_core::{
    Chain, Ctx, Detail, Error, EventKind, Http, Position, Protocol, ProtocolAdapter, RateBasis,
    RateGap, RateWindow, Rates, Source, Timestamp, Wallet,
};
use gluonscan_kamino::{
    KaminoApi, HISTORY_DAY_SECS, HISTORY_SETTLE_SECS, HISTORY_STALL_SECS, MAX_FRESH_PRICE_AGE_SECS,
    MAX_ONCHAIN_PRICE_AGE_SECS, MAX_RATE_POINT_AGE_SECS, RATE_HISTORY_ATTEMPTS,
};
use gluonscan_testing::{Match, MockChainProvider, MockClock, MockHttp};
use rust_decimal::Decimal;

const MAIN_MARKET: &str = "7u3HeHxYDLhnCoErrtycNokbQYbWGzLs6JSDqGAv5PfF";
const WALLET: &str = "So11111111111111111111111111111111111111112";

// The account `state` as the API returns it: 5 collateral shares of SOL and 200 USDC of debt, both
// frozen at the owner's last transaction (lastUpdate = NOW - 2 days). Unused slots are zeroed. Its
// `refreshedStats` are refreshed on every request, so their USD totals are today's.
const NOW: i64 = 1_800_000_000;
const OBLIGATIONS: &str = r#"[{
  "obligationAddress":"ob1",
  "deposits":{},
  "borrows":{},
  "state":{
    "lastUpdate":{"timestamp":1799827200,"slot":"1000"},
    "depositedValueSf":"864691128455135232000",
    "borrowedAssetsMarketValueSf":"230584300921369395200",
    "deposits":[{"depositReserve":"RES_SOL","depositedAmount":"5000000000","marketValueSf":"864691128455135232000"},
                {"depositReserve":"11111111111111111111111111111111","depositedAmount":"0","marketValueSf":"0"}],
    "borrows":[{"borrowReserve":"RES_USDC","borrowedAmountSf":"230584300921369395200000000","cumulativeBorrowRateBsf":{"value":["1000000","0","0","0"]},"marketValueSf":"230584300921369395200"}]
  },
  "refreshedStats":{"borrowLiquidationLimit":"370","userTotalBorrowBorrowFactorAdjusted":"200","netAccountValue":"550","userTotalDeposit":"781.25","userTotalBorrow":"200.45"}
}]"#;

const RESERVES: &str = r#"[
  {"reserve":"RES_SOL","liquidityToken":"SOL","liquidityTokenMint":"MINT_SOL","maxLtv":"0.7","supplyApy":"0.045","borrowApy":"0.02"},
  {"reserve":"RES_USDC","liquidityToken":"USDC","liquidityTokenMint":"MINT_USDC","maxLtv":"0.8","supplyApy":"0.03","borrowApy":"0.089"}
]"#;

fn mint_account(decimals: u8) -> String {
    let mut data = vec![0u8; 82];
    data[44] = decimals; // SPL mint layout: decimals at byte 44
    let b64 = base64::engine::general_purpose::STANDARD.encode(&data);
    format!(r#"{{"jsonrpc":"2.0","id":1,"result":{{"value":{{"data":["{b64}","base64"]}}}}}}"#)
}

// The newest hourly point (NOW - 30 min): the shares are worth 5.2 SOL with interest, the debt has
// grown to 200.45 USDC, and both carry today's USD value. Amounts carry fractions of a base unit and
// more fractional digits than `Decimal` holds, as the live API does.
const LIVE_TS: &str = "2027-01-15T07:30:00Z";
// Differs from the account's own stats (370 / 200) so the tests prove which one the health factor
// is derived from.
const LIVE_STATS: &str = r#""refreshedStats":{"borrowLiquidationLimit":"380","userTotalBorrowBorrowFactorAdjusted":"200"}"#;
const LIVE_BORROW: &str = r#"{"reserve":"RES_USDC","mintAddress":"MINT_USDC","amount":"200450000.76060026660765739627231855281","marketValueRefreshed":"200.450000000000000000000000000000001"}"#;
fn live_point(ts: &str) -> String {
    format!(
        r#"{{"history":[
  {{"timestamp":"2027-01-15T02:00:00Z","deposits":[{{"reserve":"RES_SOL","mintAddress":"MINT_SOL","amount":"5100000000","marketValueRefreshed":"700"}}],"borrows":[{{"reserve":"RES_USDC","mintAddress":"MINT_USDC","amount":"200400000","marketValueRefreshed":"200.4"}}]}},
  {{"timestamp":"{ts}",{LIVE_STATS},"deposits":[{{"reserve":"RES_SOL","mintAddress":"MINT_SOL","amount":"5200000000.42793513","marketValueRefreshed":"780.5"}}],"borrows":[{LIVE_BORROW}]}}
]}}"#
    )
}

fn ctx() -> Ctx {
    ctx_with(OBLIGATIONS, &live_point(LIVE_TS))
}

fn ctx_with(obligations: &str, live: &str) -> Ctx {
    let http = MockHttp::new()
        .on(Match::primary_contains("/metrics/history"), live)
        .on(Match::primary_contains("/reserves/metrics"), RESERVES)
        .on(Match::primary_contains(MAIN_MARKET), obligations)
        .on(Match::primary_contains("kamino-market"), "[]"); // JLP + Altcoins: empty
    let rpc = MockChainProvider::new()
        .on(Match::body_contains("MINT_SOL"), mint_account(9))
        .on(Match::body_contains("MINT_USDC"), mint_account(6));
    Ctx::new(Arc::new(http), Arc::new(MockClock(NOW))).with_rpc(Arc::new(rpc))
}

fn instant(rates: &Rates) -> Option<Decimal> {
    rates
        .get(RateBasis::Apy, RateWindow::Instant)
        .map(|r| r.value)
}

async fn read_err(cx: &Ctx) -> Error {
    KaminoApi::new()
        .read(
            &Wallet::Solana(WALLET.to_string()),
            Chain::Solana,
            Detail::Full,
            cx,
        )
        .await
        .expect_err("read must fail closed")
}

#[tokio::test]
async fn reads_obligation_with_reserve_join() {
    let reading = KaminoApi::new()
        .read(
            &Wallet::Solana(WALLET.to_string()),
            Chain::Solana,
            Detail::Full,
            &ctx(),
        )
        .await
        .expect("read")
        .into_inner();

    assert_eq!(reading.protocol, Protocol::Kamino);
    assert_eq!(reading.positions.len(), 1);

    let Position::Lending(p) = &reading.positions[0] else {
        panic!("expected a lending position");
    };
    // HF = borrowLiquidationLimit / borrowFactorAdjustedDebt from the point: 380 / 200 = 1.9.
    assert_eq!(
        p.health_factor,
        Some(Decimal::from_str_exact("1.9").unwrap())
    );

    // Underlying SOL from the live point (5.2), not the 5 collateral shares stored on the account,
    // valued at the refreshed $780.50, not the $750 frozen in `marketValueSf`.
    assert_eq!(p.supplied.len(), 1, "zeroed account slots are not legs");
    let sol = &p.supplied[0];
    assert_eq!(sol.amount.token.symbol, "SOL");
    assert_eq!(sol.amount.token.decimals, 9);
    assert_eq!(sol.amount.amount, Decimal::from_str_exact("5.2").unwrap());
    assert_eq!(
        sol.amount.usd.as_ref().unwrap().amount,
        Decimal::from_str_exact("780.5").unwrap()
    );
    assert_eq!(sol.max_ltv, Some(Decimal::from_str_exact("0.7").unwrap()));
    assert_eq!(
        instant(sol.rates()),
        Some(Decimal::from_str_exact("0.045").unwrap())
    );
    assert!(sol.is_collateral);

    // Debt with interest accrued since the last transaction: 200.45, not the stored 200.
    let usdc = &p.borrowed[0];
    assert_eq!(usdc.amount.token.symbol, "USDC");
    assert_eq!(
        usdc.amount.amount,
        Decimal::from_str_exact("200.45").unwrap()
    );
    assert_eq!(
        usdc.amount.usd.as_ref().unwrap().amount,
        Decimal::from_str_exact("200.45").unwrap()
    );
    assert_eq!(
        instant(usdc.rates()),
        Some(Decimal::from_str_exact("0.089").unwrap())
    );
    // The obligation address is the stable identity of the position (one owner can hold several
    // obligations across markets), so it rides as the market id.
    assert_eq!(p.market_id.as_deref(), Some("ob1"));
    // The lending market holding the obligation rides alongside, so history can be addressed as
    // "obligation|market" without rescanning every market.
    assert_eq!(p.parent_market.as_deref(), Some(MAIN_MARKET));
}

#[tokio::test]
async fn obligation_without_address_fails_closed() {
    let no_address = OBLIGATIONS.replace(r#""obligationAddress":"ob1","#, "");
    let http = MockHttp::new()
        .on(Match::primary_contains("/reserves/metrics"), RESERVES)
        .on(Match::primary_contains(MAIN_MARKET), &no_address)
        .on(Match::primary_contains("kamino-market"), "[]");
    let rpc = MockChainProvider::new()
        .on(Match::body_contains("MINT_SOL"), mint_account(9))
        .on(Match::body_contains("MINT_USDC"), mint_account(6));
    let cx = Ctx::new(Arc::new(http), Arc::new(MockClock(0))).with_rpc(Arc::new(rpc));

    let err = KaminoApi::new()
        .read(
            &Wallet::Solana(WALLET.to_string()),
            Chain::Solana,
            Detail::Full,
            &cx,
        )
        .await
        .expect_err("an obligation without its address has no stable identity");
    assert!(
        matches!(&err, Error::Integrity { message } if message.contains("obligationAddress")),
        "expected Integrity(obligationAddress), got {err:?}"
    );
}

// Same obligation as OBLIGATIONS but with the `refreshedStats` block removed, so neither
// `borrowLiquidationLimit` nor `userTotalBorrowBorrowFactorAdjusted` is present and no health factor
// can be derived — while a non-zero borrow leg is still present.
const OBLIGATIONS_DEBT_NO_HF: &str = r#"[{
  "obligationAddress":"ob1",
  "deposits":{},
  "borrows":{},
  "state":{
    "lastUpdate":{"timestamp":1799827200},
    "deposits":[{"depositReserve":"RES_SOL","depositedAmount":"5000000000","marketValueSf":"864691128455135232000"}],
    "borrows":[{"borrowReserve":"RES_USDC","borrowedAmountSf":"230584300921369395200000000","cumulativeBorrowRateBsf":{"value":["1000000","0","0","0"]},"marketValueSf":"230584300921369395200"}]
  }
}]"#;

#[tokio::test]
async fn non_array_obligations_shape_fails_closed() {
    // A 200 with an object body (not the expected array) must fail closed, not read as "no
    // positions". The main market is queried first, so returning `{}` there triggers the error.
    let http = MockHttp::new()
        .on(Match::primary_contains("/reserves/metrics"), RESERVES)
        .on(Match::primary_contains("/obligations"), "{}");
    let rpc = MockChainProvider::new();
    let cx = Ctx::new(Arc::new(http), Arc::new(MockClock(0))).with_rpc(Arc::new(rpc));

    let err = KaminoApi::new()
        .read(
            &Wallet::Solana(WALLET.to_string()),
            Chain::Solana,
            Detail::Full,
            &cx,
        )
        .await
        .expect_err("non-array obligations must fail closed");

    assert!(
        matches!(&err, Error::Integrity { message } if message.contains("non-array")),
        "expected Integrity(non-array), got {err:?}"
    );
    assert!(!err.is_retryable());
}

#[tokio::test]
async fn debt_without_health_factor_fails_closed() {
    // An obligation carrying a borrow leg but no derivable health factor must fail closed rather
    // than surface a debt position with an unknown liquidation risk.
    // Neither the account nor the point carries the stats a health factor is derived from.
    let live = live_point(LIVE_TS).replace(LIVE_STATS, r#""refreshedStats":{}"#);
    let http = MockHttp::new()
        .on(Match::primary_contains("/metrics/history"), &live)
        .on(Match::primary_contains("/reserves/metrics"), RESERVES)
        .on(Match::primary_contains(MAIN_MARKET), OBLIGATIONS_DEBT_NO_HF)
        .on(Match::primary_contains("kamino-market"), "[]");
    let rpc = MockChainProvider::new()
        .on(Match::body_contains("MINT_SOL"), mint_account(9))
        .on(Match::body_contains("MINT_USDC"), mint_account(6));
    let cx = Ctx::new(Arc::new(http), Arc::new(MockClock(NOW))).with_rpc(Arc::new(rpc));

    let err = KaminoApi::new()
        .read(
            &Wallet::Solana(WALLET.to_string()),
            Chain::Solana,
            Detail::Full,
            &cx,
        )
        .await
        .expect_err("debt with no health factor must fail closed");

    assert!(
        matches!(&err, Error::Integrity { message } if message.contains("health factor")),
        "expected Integrity(health factor), got {err:?}"
    );
    assert!(!err.is_retryable());
}

#[tokio::test]
async fn transient_obligations_transport_error_propagates() {
    // A transport failure (HTTP 429 stand-in) on the obligations request must propagate as a
    // retryable error, never be swallowed into an empty reading.
    let http = MockHttp::new()
        .on_transient(Match::primary_contains("/obligations"))
        .on(Match::primary_contains("/reserves/metrics"), RESERVES);
    let rpc = MockChainProvider::new();
    let cx = Ctx::new(Arc::new(http), Arc::new(MockClock(0))).with_rpc(Arc::new(rpc));

    let err = KaminoApi::new()
        .read(
            &Wallet::Solana(WALLET.to_string()),
            Chain::Solana,
            Detail::Full,
            &cx,
        )
        .await
        .expect_err("transient transport failure must propagate");

    assert!(err.is_retryable(), "expected retryable error, got {err:?}");
}

#[tokio::test]
async fn rejects_non_solana_chain() {
    let err = KaminoApi::new()
        .read(
            &Wallet::Solana(WALLET.to_string()),
            Chain::Ethereum,
            Detail::Full,
            &ctx(),
        )
        .await
        .expect_err("Kamino is Solana-only");
    assert!(!err.is_retryable());
}

// Two consecutive obligation snapshots; events are the per-mint deltas between them.
const HISTORY: &str = r#"{"history":[
  {"timestamp":"2026-01-01T00:00:00Z","deposits":[{"mintAddress":"MINT_SOL","amount":"5000000000"}],"borrows":[]},
  {"timestamp":"2026-01-02T00:00:00Z","deposits":[{"mintAddress":"MINT_SOL","amount":"7000000000"}],"borrows":[{"mintAddress":"MINT_USDC","amount":"100000000"}]}
]}"#;

/// The owner's obligation list in the main market, which a supplied market is checked against.
const OWNED: &str = r#"[{"obligationAddress":"ob1"}]"#;

/// A second Kamino market (JLP), where the owner holds nothing.
const OTHER_MARKET: &str = "ByVuX9fRdEHsZomwLVryQQHRhQi3yMXZ6uz6DA4gutja";

/// The clock of a history read: 2026-06-01, after the last day of every history fixture has
/// settled. A point yields no events until it settles, so a clock inside (or just after) a
/// fixture's last day would silently drop its last window.
const HISTORY_NOW: i64 = 1_780_272_000;

/// A history read against `history`, with `owned` as `WALLET`'s obligation list in the main
/// market; every other market or wallet holds nothing. The mock is returned too, so a test can
/// inspect the requests made.
fn history_ctx_with(owned: &str, history: &str) -> (Arc<MockHttp>, Ctx) {
    history_ctx_at(owned, history, HISTORY_NOW)
}

/// [`history_ctx_with`] with the clock at `now`.
fn history_ctx_at(owned: &str, history: &str, now: i64) -> (Arc<MockHttp>, Ctx) {
    let http = Arc::new(
        MockHttp::new()
            .on(
                Match::primary_contains(format!(
                    "/kamino-market/{MAIN_MARKET}/users/{WALLET}/obligations"
                )),
                owned,
            )
            .on(Match::primary_contains("/users/"), "[]")
            .on(Match::primary_contains("/reserves/metrics"), RESERVES)
            .on(Match::primary_contains("/metrics/history"), history),
    );
    let rpc = MockChainProvider::new()
        .on(Match::body_contains("MINT_SOL"), mint_account(9))
        .on(Match::body_contains("MINT_USDC"), mint_account(6));
    let cx = Ctx::new(http.clone(), Arc::new(MockClock(now))).with_rpc(Arc::new(rpc));
    (http, cx)
}

fn history_ctx(history: &str) -> Ctx {
    history_ctx_with(OWNED, history).1
}

async fn read_history_with(
    cx: &Ctx,
    selector: &str,
) -> Result<gluonscan_core::History, gluonscan_core::Error> {
    KaminoApi::new()
        .read_history(
            &Wallet::Solana(WALLET.to_string()),
            Chain::Solana,
            Some(selector),
            None,
            cx,
        )
        .await
        .map(|h| h.into_inner())
}

fn explicit() -> String {
    format!("ob1|{MAIN_MARKET}")
}

#[tokio::test]
async fn reads_obligation_history_as_snapshot_deltas() {
    let history = read_history_with(&history_ctx(HISTORY), &explicit())
        .await
        .expect("read_history");

    assert_eq!(history.protocol, Protocol::Kamino);
    assert_eq!(
        history.events.len(),
        2,
        "one SOL deposit delta + one USDC borrow delta"
    );

    let sol = history
        .events
        .iter()
        .find(|e| e.amount.token.symbol == "SOL")
        .expect("SOL event");
    assert!(matches!(sol.kind, EventKind::Deposit));
    assert_eq!(sol.amount.amount, Decimal::from_str_exact("2").unwrap()); // 7 - 5 SOL

    let usdc = history
        .events
        .iter()
        .find(|e| e.amount.token.symbol == "USDC")
        .expect("USDC event");
    assert!(matches!(usdc.kind, EventKind::Borrow));
    assert_eq!(usdc.amount.amount, Decimal::from_str_exact("100").unwrap());
}

#[tokio::test]
async fn history_requires_a_position_selector() {
    let cx = Ctx::new(Arc::new(MockHttp::new()), Arc::new(MockClock(0)))
        .with_rpc(Arc::new(MockChainProvider::new()));
    let err = KaminoApi::new()
        .read_history(
            &Wallet::Solana(WALLET.to_string()),
            Chain::Solana,
            None,
            None,
            &cx,
        )
        .await
        .expect_err("Kamino history needs a selector");
    assert!(!err.is_retryable());
}

// A selector with no explicit market ("ob1" alone) resolves the market from the owner's obligation
// lists, then reads history exactly as the "ob1|market" form would.
#[tokio::test]
async fn resolves_market_from_owner_obligations_when_selector_omits_it() {
    let http = MockHttp::new()
        .on(
            Match::primary_contains(format!("{MAIN_MARKET}/users")),
            r#"[{"obligationAddress":"ob1"}]"#,
        )
        .on(Match::primary_contains("/users/"), "[]") // the other markets hold nothing
        .on(Match::primary_contains("/reserves/metrics"), RESERVES)
        .on(Match::primary_contains("/metrics/history"), HISTORY);
    let rpc = MockChainProvider::new()
        .on(Match::body_contains("MINT_SOL"), mint_account(9))
        .on(Match::body_contains("MINT_USDC"), mint_account(6));
    let cx = Ctx::new(Arc::new(http), Arc::new(MockClock(HISTORY_NOW))).with_rpc(Arc::new(rpc));

    let history = KaminoApi::new()
        .read_history(
            &Wallet::Solana(WALLET.to_string()),
            Chain::Solana,
            Some("ob1"),
            None,
            &cx,
        )
        .await
        .expect("read_history with market resolution")
        .into_inner();

    assert_eq!(
        history.events.len(),
        2,
        "same deltas as the explicit-market form"
    );
}

// The live API prints amounts with accrued fractions of a base unit. Whole base units are compared,
// as the live reader does: 5.42 -> 7.9 SOL base units is a 2 SOL deposit, 0.5 -> 100.76 USDC base
// units a 100 USDC borrow (the 0.5 base unit is under one unit and reads as nothing held).
const FRACTIONAL_HISTORY: &str = r#"{"history":[
  {"timestamp":"2026-01-01T00:00:00Z","deposits":[{"mintAddress":"MINT_SOL","amount":"5000000000.42793513"}],"borrows":[{"mintAddress":"MINT_USDC","amount":"0.5"}]},
  {"timestamp":"2026-01-02T00:00:00Z","deposits":[{"mintAddress":"MINT_SOL","amount":"7000000000.9"}],"borrows":[{"mintAddress":"MINT_USDC","amount":"100000000.76060026660765739627231855281"}]}
]}"#;

#[tokio::test]
async fn fractional_history_amounts_give_whole_unit_deltas() {
    let history = read_history_with(&history_ctx(FRACTIONAL_HISTORY), &explicit())
        .await
        .expect("fractional amounts are read");
    assert_eq!(history.events.len(), 2, "got {:?}", history.events);
    let sol = &history.events[0];
    assert_eq!(sol.kind, EventKind::Deposit);
    assert_eq!(sol.amount.token.symbol, "SOL");
    assert_eq!(sol.amount.amount, Decimal::from_str_exact("2").unwrap());
    let usdc = &history.events[1];
    assert_eq!(usdc.kind, EventKind::Borrow);
    assert_eq!(usdc.amount.token.symbol, "USDC");
    assert_eq!(usdc.amount.amount, Decimal::from_str_exact("100").unwrap());
}

#[tokio::test]
async fn mixed_integer_and_fractional_points_give_no_phantom_events() {
    // The balance only accrues a fraction of a base unit between the first two points, then one
    // whole SOL is deposited. A fractional point read as zero would show the full balance withdrawn
    // and re-deposited, and the debt repaid and re-borrowed.
    let mixed = r#"{"history":[
  {"timestamp":"2026-01-01T00:00:00Z","deposits":[{"mintAddress":"MINT_SOL","amount":"5000000000"}],"borrows":[{"mintAddress":"MINT_USDC","amount":"100000000"}]},
  {"timestamp":"2026-01-02T00:00:00Z","deposits":[{"mintAddress":"MINT_SOL","amount":"5000000000.75"}],"borrows":[{"mintAddress":"MINT_USDC","amount":"100000000.5"}]},
  {"timestamp":"2026-01-03T00:00:00Z","deposits":[{"mintAddress":"MINT_SOL","amount":"6000000000"}],"borrows":[{"mintAddress":"MINT_USDC","amount":"100000000"}]}
]}"#;
    let history = read_history_with(&history_ctx(mixed), &explicit())
        .await
        .expect("mixed amounts are read");
    assert_eq!(history.events.len(), 1, "got {:?}", history.events);
    let sol = &history.events[0];
    assert_eq!(sol.kind, EventKind::Deposit);
    assert_eq!(sol.amount.amount, Decimal::from_str_exact("1").unwrap());
    assert_eq!(sol.at, Timestamp(1_767_398_400)); // 2026-01-03
}

#[tokio::test]
async fn unreadable_history_points_fail_closed() {
    const AMOUNT: &str = "has no numeric `amount`";
    let amount = |to: &str| HISTORY.replace(r#""amount":"7000000000""#, to);
    // Each case names the guard that must fire, so one guard cannot pass for another.
    let cases = [
        // An amount that is not a non-negative decimal the API prints.
        (amount(r#""amount":"7e9""#), AMOUNT),
        (amount(r#""amount":"-7000000000""#), AMOUNT),
        (amount(r#""amount":"7000000000.junk""#), AMOUNT),
        (amount(r#""amount":"7000000000.5.2""#), AMOUNT),
        (HISTORY.replace(r#","amount":"7000000000""#, ""), AMOUNT),
        // A leg without its mint.
        (
            HISTORY.replace(r#""mintAddress":"MINT_USDC","#, ""),
            "missing `mintAddress`",
        ),
        // A point without a side array or a timestamp.
        (
            HISTORY.replace(r#","borrows":[]"#, ""),
            "has no `borrows` array",
        ),
        (
            HISTORY.replace(r#""2026-01-01T00:00:00Z""#, r#""yesterday""#),
            "RFC 3339 `timestamp`",
        ),
        // A body without the `history` array.
        ("{}".to_string(), "has no `history` array"),
        (r#"{"history":{}}"#.to_string(), "has no `history` array"),
    ];
    for (history, guard) in cases {
        let err = read_history_with(&history_ctx(&history), &explicit())
            .await
            .expect_err("an unreadable history must fail closed");
        assert!(
            matches!(&err, Error::Integrity { message } if message.contains(guard)),
            "expected Integrity({guard}) for {history}, got {err:?}"
        );
    }
}

#[tokio::test]
async fn exponent_form_dust_leg_reads_as_nothing_held() {
    // The API prints values under 1e-7 in exponent form; such a leg is under one base unit, so it
    // is no holding and no event, and it must not fail the whole history.
    let dusty = r#"{"history":[
  {"timestamp":"2026-01-01T00:00:00Z","deposits":[{"mintAddress":"MINT_SOL","amount":"5000000000"}],"borrows":[{"mintAddress":"MINT_USDC","amount":"4e-7"}]},
  {"timestamp":"2026-01-02T00:00:00Z","deposits":[{"mintAddress":"MINT_SOL","amount":"7000000000"}],"borrows":[{"mintAddress":"MINT_USDC","amount":"5E-8"}]},
  {"timestamp":"2026-01-03T00:00:00Z","deposits":[{"mintAddress":"MINT_SOL","amount":"7000000000"}],"borrows":[{"mintAddress":"MINT_USDC","amount":"100000000"}]}
]}"#;
    let history = read_history_with(&history_ctx(dusty), &explicit())
        .await
        .expect("a dust leg in exponent form is read");
    let kinds: Vec<_> = history
        .events
        .iter()
        .map(|e| (e.kind, e.amount.token.symbol.as_str(), e.amount.amount))
        .collect();
    assert_eq!(
        kinds,
        vec![
            (EventKind::Deposit, "SOL", Decimal::from(2)),
            (EventKind::Borrow, "USDC", Decimal::from(100)),
        ],
        "only the real deposit and borrow, nothing for the dust"
    );
}

// Accrual: a held balance grows between points by its interest alone. Base units: SOL has 9
// decimals and USDC 6; at 0.2%/day a 5 SOL supply may grow 0.01 SOL (10_000_000) per day and a
// 100 USDC debt 0.2 USDC (200_000).

/// One obligation point at midnight UTC `day` days after 2026-01-01, with `(mint, base units)`
/// legs per side.
fn accrual_point(day: i64, deposits: &[(&str, &str)], borrows: &[(&str, &str)]) -> String {
    assert!(
        stall_at(day) <= HISTORY_NOW,
        "the day must be final by HISTORY_NOW, even as the newest point"
    );
    let legs = |side: &[(&str, &str)]| {
        side.iter()
            .map(|(mint, amount)| format!(r#"{{"mintAddress":"{mint}","amount":"{amount}"}}"#))
            .collect::<Vec<_>>()
            .join(",")
    };
    let ts = chrono::DateTime::from_timestamp(day_ts(day).0, 0)
        .expect("a valid day")
        .format("%Y-%m-%dT%H:%M:%SZ");
    format!(
        r#"{{"timestamp":"{ts}","deposits":[{}],"borrows":[{}]}}"#,
        legs(deposits),
        legs(borrows)
    )
}

/// When `day`'s point is settled: its last hourly point is published after the day closes. A
/// point with a newer point after it is final from here.
fn settled_at(day: i64) -> i64 {
    day_ts(day).0 + HISTORY_DAY_SECS + HISTORY_SETTLE_SECS
}

/// When `day`'s point, with no newer point after it, is accepted as final.
fn stall_at(day: i64) -> i64 {
    day_ts(day).0 + HISTORY_DAY_SECS + HISTORY_STALL_SECS
}

/// The Unix timestamp of [`accrual_point`]'s `day`.
fn day_ts(day: i64) -> Timestamp {
    Timestamp(1_767_225_600 + day * 86_400)
}

type Ev = (EventKind, String, Decimal, Timestamp);

async fn accrual_events(points: &[String]) -> Vec<Ev> {
    accrual_events_at(points, HISTORY_NOW).await
}

/// The events of a history of `points` read with the clock at `now`.
async fn accrual_events_at(points: &[String], now: i64) -> Vec<Ev> {
    accrual_read(points, None, now)
        .await
        .into_iter()
        .map(|e| (e.kind, e.amount.token.symbol, e.amount.amount, e.at))
        .collect()
}

/// The raw events of a history of `points` read from `since` with the clock at `now`.
async fn accrual_read(
    points: &[String],
    since: Option<Timestamp>,
    now: i64,
) -> Vec<gluonscan_core::HistoryEvent> {
    let history = format!(r#"{{"history":[{}]}}"#, points.join(","));
    let (_, cx) = history_ctx_at(OWNED, &history, now);
    KaminoApi::new()
        .read_history(
            &Wallet::Solana(WALLET.to_string()),
            Chain::Solana,
            Some(&explicit()),
            since,
            &cx,
        )
        .await
        .expect("read_history")
        .into_inner()
        .events
}

fn ev(kind: EventKind, symbol: &str, amount: &str, day: i64) -> Ev {
    (
        kind,
        symbol.to_string(),
        Decimal::from_str_exact(amount).unwrap(),
        day_ts(day),
    )
}

#[tokio::test]
async fn daily_accrual_is_reported_as_interest() {
    let points = [
        accrual_point(
            0,
            &[("MINT_SOL", "5000000000")],
            &[("MINT_USDC", "100000000")],
        ),
        accrual_point(
            1,
            &[("MINT_SOL", "5000400000")],
            &[("MINT_USDC", "100030000")],
        ),
        accrual_point(
            2,
            &[("MINT_SOL", "5000800000")],
            &[("MINT_USDC", "100060000")],
        ),
    ];
    assert_eq!(
        accrual_events(&points).await,
        vec![
            ev(EventKind::SupplyInterest, "SOL", "0.0004", 1),
            ev(EventKind::BorrowInterest, "USDC", "0.03", 1),
            ev(EventKind::SupplyInterest, "SOL", "0.0004", 2),
            ev(EventKind::BorrowInterest, "USDC", "0.03", 2),
        ],
        "growth within the daily bound is interest, not a deposit or a borrow"
    );

    // The synthetic id names the interest kind, so it never collides with a Deposit/Borrow id.
    let history = format!(r#"{{"history":[{},{}]}}"#, points[0], points[1]);
    let history = read_history_with(&history_ctx(&history), &explicit())
        .await
        .expect("read_history");
    let ids: Vec<_> = history.events.iter().map(|e| e.tx.as_str()).collect();
    assert_eq!(
        ids,
        vec![
            "kamino:ob1:1767312000:supply_interest:MINT_SOL",
            "kamino:ob1:1767312000:borrow_interest:MINT_USDC",
        ]
    );
}

#[tokio::test]
async fn growth_far_above_the_bound_is_a_deposit_or_borrow_of_the_whole_delta() {
    let points = [
        accrual_point(
            0,
            &[("MINT_SOL", "5000000000")],
            &[("MINT_USDC", "100000000")],
        ),
        accrual_point(
            1,
            &[("MINT_SOL", "5000400000")],
            &[("MINT_USDC", "100030000")],
        ),
        // A 2 SOL deposit and a 50 USDC borrow, each on top of the day's accrual.
        accrual_point(
            2,
            &[("MINT_SOL", "7000800000")],
            &[("MINT_USDC", "150060000")],
        ),
    ];
    assert_eq!(
        accrual_events(&points).await,
        vec![
            ev(EventKind::SupplyInterest, "SOL", "0.0004", 1),
            ev(EventKind::BorrowInterest, "USDC", "0.03", 1),
            ev(EventKind::Deposit, "SOL", "2.0004", 2),
            ev(EventKind::Borrow, "USDC", "50.03", 2),
        ]
    );
}

#[tokio::test]
async fn the_bound_scales_with_the_time_between_points() {
    // 0.015 SOL and 0.3 USDC: over one day's bound (0.01 / 0.2), within two days' (0.02 / 0.4).
    let two_days = [
        accrual_point(
            0,
            &[("MINT_SOL", "5000000000")],
            &[("MINT_USDC", "100000000")],
        ),
        accrual_point(
            2,
            &[("MINT_SOL", "5015000000")],
            &[("MINT_USDC", "100300000")],
        ),
    ];
    assert_eq!(
        accrual_events(&two_days).await,
        vec![
            ev(EventKind::SupplyInterest, "SOL", "0.015", 2),
            ev(EventKind::BorrowInterest, "USDC", "0.3", 2),
        ],
        "a two-day gap allows two days of accrual"
    );

    let one_day = [
        accrual_point(
            0,
            &[("MINT_SOL", "5000000000")],
            &[("MINT_USDC", "100000000")],
        ),
        accrual_point(
            1,
            &[("MINT_SOL", "5015000000")],
            &[("MINT_USDC", "100300000")],
        ),
    ];
    assert_eq!(
        accrual_events(&one_day).await,
        vec![
            ev(EventKind::Deposit, "SOL", "0.015", 1),
            ev(EventKind::Borrow, "USDC", "0.3", 1),
        ],
        "the same growth over one day is over the bound"
    );
}

#[tokio::test]
async fn a_long_data_gap_credits_two_days_of_accrual() {
    // 103 days between points (a real gap in the API's data): uncapped, the bound would allow
    // 20.6% of the balance. A 1% top-up (0.05 SOL, 1 USDC) is over two days' bound (0.02 / 0.4).
    let top_up = [
        accrual_point(
            0,
            &[("MINT_SOL", "5000000000")],
            &[("MINT_USDC", "100000000")],
        ),
        accrual_point(
            103,
            &[("MINT_SOL", "5050000000")],
            &[("MINT_USDC", "101000000")],
        ),
    ];
    assert_eq!(
        accrual_events(&top_up).await,
        vec![
            ev(EventKind::Deposit, "SOL", "0.05", 103),
            ev(EventKind::Borrow, "USDC", "1", 103),
        ],
        "growth over two days' bound across a long gap is an action"
    );

    // Exactly two days' bound across the same gap is still interest.
    let accrued = [
        accrual_point(
            0,
            &[("MINT_SOL", "5000000000")],
            &[("MINT_USDC", "100000000")],
        ),
        accrual_point(
            103,
            &[("MINT_SOL", "5020000000")],
            &[("MINT_USDC", "100400000")],
        ),
    ];
    assert_eq!(
        accrual_events(&accrued).await,
        vec![
            ev(EventKind::SupplyInterest, "SOL", "0.02", 103),
            ev(EventKind::BorrowInterest, "USDC", "0.4", 103),
        ]
    );
}

/// Days 0-3 of an obligation with two reserves supplied (SOL, USDC) and one borrowed (USDC): day
/// 1 accrues on every leg, day 2 deposits 2 SOL and 500 USDC on top of the accrual, day 3 accrues
/// again and is day 2's successor.
fn two_reserve_days() -> [String; 4] {
    [
        accrual_point(
            0,
            &[("MINT_SOL", "5000000000"), ("MINT_USDC", "1000000000")],
            &[("MINT_USDC", "100000000")],
        ),
        accrual_point(
            1,
            &[("MINT_SOL", "5000400000"), ("MINT_USDC", "1000100000")],
            &[("MINT_USDC", "100030000")],
        ),
        accrual_point(
            2,
            &[("MINT_SOL", "7000800000"), ("MINT_USDC", "1500200000")],
            &[("MINT_USDC", "100060000")],
        ),
        accrual_point(
            3,
            &[("MINT_SOL", "7002000000"), ("MINT_USDC", "1501000000")],
            &[("MINT_USDC", "100090000")],
        ),
    ]
}

fn two_reserve_day1() -> Vec<Ev> {
    vec![
        ev(EventKind::SupplyInterest, "SOL", "0.0004", 1),
        ev(EventKind::SupplyInterest, "USDC", "0.1", 1),
        ev(EventKind::BorrowInterest, "USDC", "0.03", 1),
    ]
}

fn two_reserve_day2() -> Vec<Ev> {
    vec![
        ev(EventKind::Deposit, "SOL", "2.0004", 2),
        ev(EventKind::Deposit, "USDC", "500.1", 2),
        ev(EventKind::BorrowInterest, "USDC", "0.03", 2),
    ]
}

fn day_txs(events: &[gluonscan_core::HistoryEvent], day: i64) -> Vec<String> {
    events
        .iter()
        .filter(|e| e.at == day_ts(day))
        .map(|e| e.tx.clone())
        .collect()
}

#[tokio::test]
async fn a_day_yields_no_events_until_its_point_settles() {
    // Day 2's point is revised by the API until day 2's 23:00 hourly point is published, after
    // day 2 closes. Day 3's point follows it, so only the clock holds day 2 back. Every leg of the
    // held window (two supplied reserves and the borrow) is held and released together.
    let points = two_reserve_days();
    let day3 = day_ts(3).0;
    // From day 1's settlement until one second before day 2's, including day 3 00:00, when day 2
    // has closed but its last hourly point is not published yet.
    for now in [
        settled_at(1),
        day_ts(2).0 + 12 * 3_600,
        day3,
        settled_at(2) - 1,
    ] {
        assert_eq!(
            accrual_events_at(&points, now).await,
            two_reserve_day1(),
            "day 2's point is not final at {now}: only the settled days' windows"
        );
    }

    let mut all = two_reserve_day1();
    all.extend(two_reserve_day2());
    assert_eq!(
        accrual_events_at(&points, settled_at(2)).await,
        all,
        "once day 2's point settles (with a successor) its window is emitted"
    );
    assert_eq!(
        settled_at(2),
        day3 + 4 * 3_600,
        "settles 4h after the day closes"
    );

    // A day released early keeps its ids in every later read.
    let early = accrual_read(&points, None, settled_at(1)).await;
    let later = accrual_read(&points, None, settled_at(2)).await;
    assert_eq!(day_txs(&early, 1).len(), 3);
    assert_eq!(day_txs(&early, 1), day_txs(&later, 1));
}

#[tokio::test]
async fn the_newest_point_waits_for_a_successor_or_the_stall_bound() {
    let day0 = accrual_point(
        0,
        &[("MINT_SOL", "5000000000")],
        &[("MINT_USDC", "100000000")],
    );
    let day1 = accrual_point(
        1,
        &[("MINT_SOL", "5000400000")],
        &[("MINT_USDC", "100030000")],
    );
    let day2 = accrual_point(
        2,
        &[("MINT_SOL", "5000800000")],
        &[("MINT_USDC", "100060000")],
    );
    let day1_events = vec![
        ev(EventKind::SupplyInterest, "SOL", "0.0004", 1),
        ev(EventKind::BorrowInterest, "USDC", "0.03", 1),
    ];

    // Day 1 is the newest point: settled, it may still miss its last hours if publication
    // stalled, so it waits for the series to stay silent past the stall bound.
    let newest = [day0.clone(), day1.clone()];
    for now in [settled_at(1), day_ts(2).0 + 36 * 3_600, stall_at(1) - 1] {
        assert_eq!(
            accrual_events_at(&newest, now).await,
            vec![],
            "day 1 has no successor and the series is not stalled at {now}"
        );
    }
    assert_eq!(
        accrual_events_at(&newest, stall_at(1)).await,
        day1_events,
        "a series silent past the stall bound is final"
    );
    assert_eq!(stall_at(1), day_ts(2).0 + 2 * 86_400);

    // With day 2's point after it, day 1 is final at plain settlement.
    let succeeded = [day0, day1, day2];
    assert_eq!(
        accrual_events_at(&succeeded, settled_at(1) - 1).await,
        vec![]
    );
    assert_eq!(
        accrual_events_at(&succeeded, settled_at(1)).await,
        day1_events
    );
}

#[tokio::test]
async fn since_and_the_settle_gate_return_a_held_day_exactly_once() {
    // A consumer checkpointed on day 1's events (since = day 1) reads again: day 2 is absent until
    // it settles, then comes back alone, older than the read that was missing it.
    let points = two_reserve_days();
    let since = Some(day_ts(1));
    assert!(accrual_read(&points, since, settled_at(2) - 1)
        .await
        .is_empty());
    let released: Vec<Ev> = accrual_read(&points, since, settled_at(2))
        .await
        .into_iter()
        .map(|e| (e.kind, e.amount.token.symbol, e.amount.amount, e.at))
        .collect();
    assert_eq!(released, two_reserve_day2());
}

#[tokio::test]
async fn a_clock_before_the_points_yields_no_events() {
    let points = [
        accrual_point(
            0,
            &[("MINT_SOL", "5000000000")],
            &[("MINT_USDC", "100000000")],
        ),
        accrual_point(
            1,
            &[("MINT_SOL", "5000400000")],
            &[("MINT_USDC", "100030000")],
        ),
    ];
    for now in [
        i64::MIN,
        0,
        day_ts(0).0 - 1,
        day_ts(1).0 - 1,
        settled_at(1) - 1,
    ] {
        assert_eq!(
            accrual_events_at(&points, now).await,
            vec![],
            "no settled point at {now}"
        );
    }
}

#[tokio::test]
async fn growth_at_the_bound_is_interest_and_just_above_is_an_action() {
    let at = [
        accrual_point(
            0,
            &[("MINT_SOL", "5000000000")],
            &[("MINT_USDC", "100000000")],
        ),
        accrual_point(
            1,
            &[("MINT_SOL", "5010000000")],
            &[("MINT_USDC", "100200000")],
        ),
    ];
    assert_eq!(
        accrual_events(&at).await,
        vec![
            ev(EventKind::SupplyInterest, "SOL", "0.01", 1),
            ev(EventKind::BorrowInterest, "USDC", "0.2", 1),
        ],
        "exactly 0.2% in one day is still interest"
    );

    // One base unit over the bound on each side.
    let above = [
        accrual_point(
            0,
            &[("MINT_SOL", "5000000000")],
            &[("MINT_USDC", "100000000")],
        ),
        accrual_point(
            1,
            &[("MINT_SOL", "5010000001")],
            &[("MINT_USDC", "100200001")],
        ),
    ];
    assert_eq!(
        accrual_events(&above).await,
        vec![
            ev(EventKind::Deposit, "SOL", "0.010000001", 1),
            ev(EventKind::Borrow, "USDC", "0.200001", 1),
        ]
    );
}

#[tokio::test]
async fn decreases_stay_withdraw_and_repay() {
    let points = [
        accrual_point(
            0,
            &[("MINT_SOL", "5000000000")],
            &[("MINT_USDC", "100000000")],
        ),
        accrual_point(
            1,
            &[("MINT_SOL", "5000400000")],
            &[("MINT_USDC", "100030000")],
        ),
        // 1 SOL withdrawn and 40 USDC repaid.
        accrual_point(
            2,
            &[("MINT_SOL", "4000400000")],
            &[("MINT_USDC", "60030000")],
        ),
        // A fall far smaller than a day's accrual is still a withdrawal / repayment.
        accrual_point(
            3,
            &[("MINT_SOL", "4000300000")],
            &[("MINT_USDC", "60020000")],
        ),
    ];
    assert_eq!(
        accrual_events(&points).await,
        vec![
            ev(EventKind::SupplyInterest, "SOL", "0.0004", 1),
            ev(EventKind::BorrowInterest, "USDC", "0.03", 1),
            ev(EventKind::Withdraw, "SOL", "1", 2),
            ev(EventKind::Repay, "USDC", "40", 2),
            ev(EventKind::Withdraw, "SOL", "0.0001", 3),
            ev(EventKind::Repay, "USDC", "0.01", 3),
        ]
    );
}

#[tokio::test]
async fn growth_from_zero_is_a_deposit_or_borrow() {
    let points = [
        accrual_point(0, &[("MINT_SOL", "5000000000")], &[]),
        // A first borrow opens the debt, however small.
        accrual_point(1, &[("MINT_SOL", "5000400000")], &[("MINT_USDC", "10000")]),
        accrual_point(2, &[("MINT_SOL", "5000800000")], &[("MINT_USDC", "10000")]),
    ];
    assert_eq!(
        accrual_events(&points).await,
        vec![
            ev(EventKind::SupplyInterest, "SOL", "0.0004", 1),
            ev(EventKind::Borrow, "USDC", "0.01", 1),
            ev(EventKind::SupplyInterest, "SOL", "0.0004", 2),
        ]
    );

    // A supply opened from nothing is a deposit, however small.
    let opened = [
        accrual_point(0, &[], &[("MINT_USDC", "100000000")]),
        accrual_point(1, &[("MINT_SOL", "1000")], &[("MINT_USDC", "100030000")]),
    ];
    assert_eq!(
        accrual_events(&opened).await,
        vec![
            ev(EventKind::Deposit, "SOL", "0.000001", 1),
            ev(EventKind::BorrowInterest, "USDC", "0.03", 1),
        ]
    );
}

#[tokio::test]
async fn non_base58_selector_is_refused_before_any_request() {
    for selector in [
        format!("ob1/../x|{MAIN_MARKET}"),
        "ob1?x=1".to_string(),
        format!("ob1|{MAIN_MARKET}/../x"),
        "ob1|".to_string(),
        format!("|{MAIN_MARKET}"),
        "0b1".to_string(),
    ] {
        let (http, cx) = history_ctx_with(OWNED, HISTORY);
        let err = read_history_with(&cx, &selector)
            .await
            .expect_err("a non-base58 selector is refused");
        assert!(
            matches!(&err, Error::Permanent { message } if message.contains("base58")),
            "expected Permanent(base58) for {selector:?}, got {err:?}"
        );
        assert!(
            http.calls().is_empty(),
            "no request for {selector:?}: {:?}",
            http.calls()
        );
    }

    let (http, cx) = history_ctx_with(OWNED, HISTORY);
    let err = KaminoApi::new()
        .read_history(
            &Wallet::Solana("So1/../x".to_string()),
            Chain::Solana,
            Some(&explicit()),
            None,
            &cx,
        )
        .await
        .expect_err("a non-base58 wallet is refused");
    assert!(matches!(err, Error::Permanent { .. }), "got {err:?}");
    assert!(http.calls().is_empty());
}

#[tokio::test]
async fn foreign_obligation_with_a_market_is_refused() {
    // The supplied market holds other obligations for this wallet, and one that differs from the
    // selector only in case (base58 is case-sensitive): ob1 is not the owner's.
    let (http, cx) = history_ctx_with(
        r#"[{"obligationAddress":"ob2"},{"obligationAddress":"oB1"}]"#,
        HISTORY,
    );
    let err = read_history_with(&cx, &explicit())
        .await
        .expect_err("another owner's obligation is refused");
    assert!(
        matches!(&err, Error::Permanent { message } if message.contains("not held by the owner")),
        "expected Permanent(not held), got {err:?}"
    );
    assert!(
        !http
            .calls()
            .iter()
            .any(|(url, _)| url.contains("/metrics/history")),
        "the foreign obligation's history is never fetched"
    );
}

#[tokio::test]
async fn ownership_is_checked_in_the_supplied_market_for_the_owner() {
    // ob1 is WALLET's in the main market only. Naming another market, or reading as another
    // wallet, must look the obligation up there and refuse it.
    let other_wallet = "4Nd1mBQtrMJVYVfKf2PJy9NZUZdTAsp7D4xWLs4gDB4T";
    for (wallet, market) in [(WALLET, OTHER_MARKET), (other_wallet, MAIN_MARKET)] {
        let (http, cx) = history_ctx_with(OWNED, HISTORY);
        let err = KaminoApi::new()
            .read_history(
                &Wallet::Solana(wallet.to_string()),
                Chain::Solana,
                Some(&format!("ob1|{market}")),
                None,
                &cx,
            )
            .await
            .expect_err("an obligation not held there is refused");
        assert!(
            matches!(&err, Error::Permanent { message } if message.contains("not held by the owner")),
            "expected Permanent(not held) for {wallet} in {market}, got {err:?}"
        );
        assert_eq!(
            http.calls()
                .iter()
                .map(|(url, _)| url.as_str())
                .collect::<Vec<_>>(),
            vec![format!(
                "https://api.kamino.finance/kamino-market/{market}/users/{wallet}/obligations"
            )],
            "only the ownership list of that market and wallet is read"
        );
    }
}

#[tokio::test]
async fn ownership_read_failure_is_retryable_never_ok() {
    let http = MockHttp::new()
        .on_transient(Match::primary_contains("/users/"))
        .on(Match::primary_contains("/reserves/metrics"), RESERVES)
        .on(Match::primary_contains("/metrics/history"), HISTORY);
    let rpc = MockChainProvider::new()
        .on(Match::body_contains("MINT_SOL"), mint_account(9))
        .on(Match::body_contains("MINT_USDC"), mint_account(6));
    let cx = Ctx::new(Arc::new(http), Arc::new(MockClock(HISTORY_NOW))).with_rpc(Arc::new(rpc));
    let err = read_history_with(&cx, &explicit())
        .await
        .expect_err("an unverified ownership is not a history");
    assert!(err.is_retryable(), "expected retryable, got {err:?}");

    // A malformed ownership list fails closed too.
    let (_, cx) = history_ctx_with("{}", HISTORY);
    let err = read_history_with(&cx, &explicit())
        .await
        .expect_err("a malformed ownership list is not a history");
    assert!(matches!(err, Error::Integrity { .. }), "got {err:?}");
}

#[tokio::test]
async fn stale_history_point_reads_the_obligation_on_chain() {
    // Newest point 4.5h old: the API stopped refreshing this obligation, so the chain is read.
    let (rpc, cx) = onchain_ctx(
        OBLIGATIONS,
        &live_point("2027-01-15T03:30:00Z"),
        &onchain_reserves(),
    );
    assert_onchain_legs(&read_lending(&cx).await);
    assert_eq!(multiple_accounts_calls(&rpc), 1);
}

#[tokio::test]
async fn transaction_after_newest_point_reads_the_obligation_on_chain() {
    // The owner transacted after the newest point (lastUpdate = NOW - 10 min), so the point misses
    // that deposit, withdraw, borrow or repay: the legs come from the account and its reserves.
    let (rpc, cx) = onchain_ctx(&moved(), &live_point(LIVE_TS), &onchain_reserves());
    let p = read_lending(&cx).await;
    assert_onchain_legs(&p);
    // Every reserve in one call, so all come from the same slot.
    let calls = rpc.calls();
    let batch: Vec<_> = calls
        .iter()
        .filter(|(m, _)| m == "getMultipleAccounts")
        .collect();
    assert_eq!(batch.len(), 1);
    assert!(batch[0].1.contains(SOL_RESERVE) && batch[0].1.contains(USDC_RESERVE));
}

#[tokio::test]
async fn reserve_mismatch_between_account_and_point_fails_closed() {
    // The point carries no debt while the account holds a USDC borrow: it is not this obligation.
    let live = live_point(LIVE_TS).replace(LIVE_BORROW, "");
    let err = read_err(&ctx_with(OBLIGATIONS, &live)).await;
    assert!(
        matches!(&err, Error::Integrity { message } if message.contains("borrows differ")),
        "expected Integrity(borrows differ), got {err:?}"
    );
    assert!(!err.is_retryable());
}

#[tokio::test]
async fn obligation_without_history_points_reads_the_obligation_on_chain() {
    // A new obligation has no point until the API publishes its first hour.
    let (_, cx) = onchain_ctx(OBLIGATIONS, r#"{"history":[]}"#, &onchain_reserves());
    assert_onchain_legs(&read_lending(&cx).await);
}

#[tokio::test]
async fn history_without_array_fails_closed() {
    let err = read_err(&ctx_with(OBLIGATIONS, "{}")).await;
    assert!(matches!(&err, Error::Integrity { .. }), "got {err:?}");
}

#[tokio::test]
async fn point_exactly_max_age_is_accepted_and_one_second_more_is_not() {
    // NOW is 08:00:00; a point at 04:00:00 is exactly MAX_POINT_AGE_SECS old.
    let (rpc, at_limit) = onchain_ctx(
        OBLIGATIONS,
        &live_point("2027-01-15T04:00:00Z"),
        &onchain_reserves(),
    );
    let p = read_lending(&at_limit).await;
    assert_eq!(
        p.health_factor,
        Some(Decimal::from_str_exact("1.9").unwrap()),
        "from the point"
    );
    assert_eq!(multiple_accounts_calls(&rpc), 0);

    let (rpc, aged) = onchain_ctx(
        OBLIGATIONS,
        &live_point("2027-01-15T03:59:59Z"),
        &onchain_reserves(),
    );
    assert_onchain_legs(&read_lending(&aged).await);
    assert_eq!(multiple_accounts_calls(&rpc), 1);
}

#[tokio::test]
async fn missing_last_update_fails_closed() {
    // Without the account's last update the "transacted after the point" check cannot run.
    let no_update = OBLIGATIONS.replace(
        r#""lastUpdate":{"timestamp":1799827200,"slot":"1000"},"#,
        "",
    );
    let err = read_err(&ctx_with(&no_update, &live_point(LIVE_TS))).await;
    assert!(
        matches!(&err, Error::Integrity { message } if message.contains("lastUpdate")),
        "expected Integrity(lastUpdate), got {err:?}"
    );
    assert!(!err.is_retryable());
}

#[tokio::test]
async fn sub_unit_debt_is_skipped_on_both_sides() {
    // A partial repay left less than one base unit of USDC debt: below 2^60 in the account, "0.4"
    // (or, under 1e-7, exponent form) in the point. Neither side counts it, so the read succeeds
    // with no borrow leg.
    let dust_state = OBLIGATIONS.replace("230584300921369395200000000", "461168601842738790");
    for amount in ["0.4", "4e-7"] {
        let dust_live = live_point(LIVE_TS).replace(
            LIVE_BORROW,
            &format!(
                r#"{{"reserve":"RES_USDC","mintAddress":"MINT_USDC","amount":"{amount}","marketValueRefreshed":"4e-13"}}"#
            ),
        );
        let reading = KaminoApi::new()
            .read(
                &Wallet::Solana(WALLET.to_string()),
                Chain::Solana,
                Detail::Full,
                &ctx_with(&dust_state, &dust_live),
            )
            .await
            .unwrap_or_else(|e| panic!("dust debt {amount} is not a mismatch: {e:?}"))
            .into_inner();
        let Position::Lending(p) = &reading.positions[0] else {
            panic!("expected a lending position");
        };
        assert!(p.borrowed.is_empty(), "{amount}");
        assert_eq!(p.supplied.len(), 1, "{amount}");
    }
}

#[tokio::test]
async fn missing_leg_usd_fails_closed() {
    let live = live_point(LIVE_TS).replace(r#","marketValueRefreshed":"780.5""#, "");
    let err = read_err(&ctx_with(OBLIGATIONS, &live)).await;
    assert!(
        matches!(&err, Error::Integrity { message } if message.contains("marketValueRefreshed")),
        "expected Integrity(marketValueRefreshed), got {err:?}"
    );
}

#[tokio::test]
async fn emptied_obligation_is_read_without_a_history_point() {
    // Every slot zeroed: the obligation is still listed but holds nothing. No history is fetched
    // (the mock has none to serve), and the position comes back empty.
    let empty = r#"[{
  "obligationAddress":"ob1",
  "state":{
    "lastUpdate":{"timestamp":1799827200},
    "deposits":[{"depositReserve":"11111111111111111111111111111111","depositedAmount":"0"}],
    "borrows":[{"borrowReserve":"11111111111111111111111111111111","borrowedAmountSf":"0"}]
  }
}]"#;
    let http = MockHttp::new()
        .on(Match::primary_contains("/reserves/metrics"), RESERVES)
        .on(Match::primary_contains(MAIN_MARKET), empty)
        .on(Match::primary_contains("kamino-market"), "[]");
    let cx = Ctx::new(Arc::new(http), Arc::new(MockClock(NOW)))
        .with_rpc(Arc::new(MockChainProvider::new()));
    let reading = KaminoApi::new()
        .read(
            &Wallet::Solana(WALLET.to_string()),
            Chain::Solana,
            Detail::Full,
            &cx,
        )
        .await
        .expect("an emptied obligation reads without history")
        .into_inner();
    let Position::Lending(p) = &reading.positions[0] else {
        panic!("expected a lending position");
    };
    assert!(p.supplied.is_empty() && p.borrowed.is_empty());
}

#[tokio::test]
async fn non_base58_obligation_address_fails_closed() {
    let bad = OBLIGATIONS.replace(
        r#""obligationAddress":"ob1""#,
        r#""obligationAddress":"ob1/../x""#,
    );
    let err = read_err(&ctx_with(&bad, &live_point(LIVE_TS))).await;
    assert!(
        matches!(&err, Error::Integrity { message } if message.contains("base58")),
        "expected Integrity(base58), got {err:?}"
    );
}

#[tokio::test]
async fn exponent_notation_usd_is_read() {
    // The API prints values under 1e-7 in exponent form; a real leg can carry one too.
    let live = live_point(LIVE_TS).replace(
        r#""marketValueRefreshed":"780.5""#,
        r#""marketValueRefreshed":"7.805e2""#,
    );
    let reading = KaminoApi::new()
        .read(
            &Wallet::Solana(WALLET.to_string()),
            Chain::Solana,
            Detail::Full,
            &ctx_with(OBLIGATIONS, &live),
        )
        .await
        .expect("exponent USD parses")
        .into_inner();
    let Position::Lending(p) = &reading.positions[0] else {
        panic!("expected a lending position");
    };
    assert_eq!(
        p.supplied[0].amount.usd.as_ref().unwrap().amount,
        Decimal::from_str_exact("780.5").unwrap()
    );
}

#[tokio::test]
async fn negative_leg_usd_fails_closed() {
    let live = live_point(LIVE_TS).replace(
        r#""marketValueRefreshed":"780.5""#,
        r#""marketValueRefreshed":"-780.5""#,
    );
    let err = read_err(&ctx_with(OBLIGATIONS, &live)).await;
    assert!(
        matches!(&err, Error::Integrity { message } if message.contains("marketValueRefreshed")),
        "expected Integrity(marketValueRefreshed), got {err:?}"
    );
    assert!(!err.is_retryable());
}

#[tokio::test]
async fn account_without_leg_arrays_fails_closed() {
    // A `state` missing its leg arrays is unreadable, not an emptied obligation.
    let no_borrows = OBLIGATIONS.replace(
        r#""borrows":[{"borrowReserve""#,
        r#""borrowz":[{"borrowReserve""#,
    );
    let err = read_err(&ctx_with(&no_borrows, &live_point(LIVE_TS))).await;
    assert!(
        matches!(&err, Error::Integrity { message } if message.contains("state.borrows")),
        "expected Integrity(state.borrows), got {err:?}"
    );
    assert!(!err.is_retryable());
}

// Reserve addresses must be base58 to be requested, so the rate-history tests rename the reserves.
const SOL_RESERVE: &str = "ResSoL";
const USDC_RESERVE: &str = "ResUsdc";

fn base58_reserves(s: &str) -> String {
    s.replace("RES_SOL", SOL_RESERVE)
        .replace("RES_USDC", USDC_RESERVE)
}

/// A week of hourly USDC reserve history ending one hour before `NOW` (07:00Z), shaped like the
/// live `reserves/{reserve}/metrics/history` response. The borrow APY spikes to 40% at 23:00Z and
/// 00:00Z every day, as Kamino's USDC reserve does around the daily rollover; the rest of the day
/// it sits at 6.8% over the last 24h and 6% before that. Supply is a flat 5%.
fn usdc_rate_history() -> String {
    usdc_rate_history_ending(NOW - 3600)
}

/// [`usdc_rate_history`] with its newest point at `newest`.
fn usdc_rate_history_ending(newest: i64) -> String {
    let points: Vec<String> = (0..168)
        .map(|i| {
            let ts = newest - i * 3600;
            let hour = (ts / 3600) % 24;
            let borrow = if hour == 23 || hour == 0 {
                "0.4"
            } else if i < 24 {
                "0.068"
            } else {
                "0.06"
            };
            let stamp = chrono::DateTime::from_timestamp(ts, 0)
                .unwrap()
                .format("%Y-%m-%dT%H:%M:%S.000Z");
            format!(
                r#"{{"timestamp":"{stamp}","metrics":{{"symbol":"USDC","borrowInterestAPY":{borrow},"supplyInterestAPY":0.05}}}}"#
            )
        })
        .collect();
    format!(
        r#"{{"reserve":"{USDC_RESERVE}","history":[{}]}}"#,
        points.join(",")
    )
}

fn rated_ctx(usdc_history: Option<String>) -> Ctx {
    ctx_over(Arc::new(rated_http(usdc_history)))
}

fn rated_http(usdc_history: Option<String>) -> MockHttp {
    let mut http = MockHttp::new();
    http = match usdc_history {
        Some(body) => http.on(
            Match::primary_contains(format!("/reserves/{USDC_RESERVE}/metrics/history")),
            body,
        ),
        None => http.on_transient(Match::primary_contains(format!(
            "/reserves/{USDC_RESERVE}/metrics/history"
        ))),
    };
    http
        // The SOL reserve's history is unavailable on every attempt.
        .on_transient(Match::primary_contains(format!(
            "/reserves/{SOL_RESERVE}/metrics/history"
        )))
        .on(
            Match::primary_contains("/obligations/"),
            base58_reserves(&live_point(LIVE_TS)),
        )
        .on(
            Match::primary_contains("/reserves/metrics"),
            base58_reserves(RESERVES),
        )
        .on(
            Match::primary_contains(MAIN_MARKET),
            base58_reserves(OBLIGATIONS),
        )
        .on(Match::primary_contains("kamino-market"), "[]")
}

fn ctx_over(http: Arc<dyn Http>) -> Ctx {
    let rpc = MockChainProvider::new()
        .on(Match::body_contains("MINT_SOL"), mint_account(9))
        .on(Match::body_contains("MINT_USDC"), mint_account(6));
    Ctx::new(http, Arc::new(MockClock(NOW))).with_rpc(Arc::new(rpc))
}

fn usdc_history_url() -> String {
    format!("/reserves/{USDC_RESERVE}/metrics/history")
}

/// How many requests went to the USDC reserve's rate history.
fn usdc_history_calls(http: &MockHttp) -> usize {
    let url = usdc_history_url();
    http.calls()
        .iter()
        .filter(|(u, _)| u.contains(&url))
        .count()
}

/// Fails the first `failures` requests whose URL contains `url` with a retryable 503, then hands
/// every request to `inner`.
struct FlakyHttp {
    inner: MockHttp,
    url: String,
    failures: std::sync::Mutex<u32>,
}

#[async_trait]
impl Http for FlakyHttp {
    async fn post(
        &self,
        url: &str,
        body: String,
        headers: &[(&str, &str)],
    ) -> Result<String, Error> {
        self.inner.post(url, body, headers).await
    }

    async fn get(&self, url: &str, headers: &[(&str, &str)]) -> Result<String, Error> {
        if url.contains(&self.url) {
            let mut failures = self.failures.lock().unwrap();
            if *failures > 0 {
                *failures -= 1;
                return Err(Error::Transient {
                    message: "HTTP 503".into(),
                    retry_after: None,
                });
            }
        }
        self.inner.get(url, headers).await
    }
}

const W24: RateWindow = RateWindow::Trailing { hours: 24 };
const W168: RateWindow = RateWindow::Trailing { hours: 168 };

async fn read_lending(cx: &Ctx) -> gluonscan_core::LendingPosition {
    let reading = KaminoApi::new()
        .read(
            &Wallet::Solana(WALLET.to_string()),
            Chain::Solana,
            Detail::Full,
            cx,
        )
        .await
        .expect("read")
        .into_inner();
    let Position::Lending(p) = &reading.positions[0] else {
        panic!("expected a lending position");
    };
    p.clone()
}

#[tokio::test]
async fn trailing_means_smooth_the_daily_borrow_spike() {
    let p = read_lending(&rated_ctx(Some(usdc_rate_history()))).await;
    let usdc = p.borrowed[0].rates();
    let w24 = RateWindow::Trailing { hours: 24 };
    let w168 = RateWindow::Trailing { hours: 168 };

    // The instantaneous rate from reserves/metrics, dated at the read.
    let instant_rate = usdc.get(RateBasis::Apy, RateWindow::Instant).unwrap();
    assert_eq!(
        instant_rate.value,
        Decimal::from_str_exact("0.089").unwrap()
    );
    assert_eq!(instant_rate.as_of, Timestamp(NOW));

    // 24h: 22 points at 6.8% and the two spike hours at 40% -> 2.296 / 24.
    let day = usdc.get(RateBasis::Apy, w24).expect("24h window covered");
    assert_eq!(
        day.value.round_dp(10),
        Decimal::from_str_exact("0.0956666667").unwrap()
    );
    // 7d: 14 spike hours, 22 hours at 6.8%, 132 at 6% -> 15.016 / 168.
    let week = usdc.get(RateBasis::Apy, w168).expect("7d window covered");
    assert_eq!(
        week.value.round_dp(10),
        Decimal::from_str_exact("0.0893809524").unwrap()
    );
    for r in [day, week] {
        assert_eq!(r.as_of, Timestamp(NOW - 3600), "dated at the newest point");
        assert_eq!(r.source, Source::Api);
        assert_eq!(r.basis, RateBasis::Apy);
    }
    assert_eq!(usdc.len(), 3);

    assert!(usdc.gaps().is_empty());

    // The supplied SOL leg: its history failed, so only the instantaneous rate remains and both
    // trailing windows say why.
    let sol = p.supplied[0].rates();
    assert_eq!(sol.len(), 1);
    assert_eq!(
        instant(sol),
        Some(Decimal::from_str_exact("0.045").unwrap())
    );
    assert_eq!(
        sol.gaps(),
        &[(W24, RateGap::Unavailable), (W168, RateGap::Unavailable)]
    );
}

#[tokio::test]
async fn rate_history_failing_every_attempt_is_unavailable_and_never_fails_the_read() {
    let http = Arc::new(rated_http(None));
    let p = read_lending(&ctx_over(http.clone())).await;
    let usdc = p.borrowed[0].rates();
    assert_eq!(usdc.len(), 1, "only the instantaneous rate");
    assert_eq!(
        instant(usdc),
        Some(Decimal::from_str_exact("0.089").unwrap())
    );
    assert_eq!(
        usdc.gaps(),
        &[(W24, RateGap::Unavailable), (W168, RateGap::Unavailable)]
    );
    assert_eq!(
        usdc_history_calls(&http),
        RATE_HISTORY_ATTEMPTS as usize,
        "a retryable failure is retried, then given up"
    );
    assert_eq!(
        p.borrowed[0].amount.amount,
        Decimal::from_str_exact("200.45").unwrap()
    );
}

#[tokio::test]
async fn a_transient_rate_history_failure_is_retried_for_that_reserve() {
    let http = Arc::new(FlakyHttp {
        inner: rated_http(Some(usdc_rate_history())),
        url: usdc_history_url(),
        failures: std::sync::Mutex::new(RATE_HISTORY_ATTEMPTS - 1),
    });
    let p = read_lending(&ctx_over(http.clone())).await;
    let usdc = p.borrowed[0].rates();
    assert!(usdc.get(RateBasis::Apy, W24).is_some());
    assert!(usdc.get(RateBasis::Apy, W168).is_some());
    assert!(usdc.gaps().is_empty());
    assert_eq!(
        usdc_history_calls(&http.inner),
        1,
        "the attempt after the 503s reached the source"
    );
    assert_eq!(*http.failures.lock().unwrap(), 0);
}

#[tokio::test]
async fn an_unreadable_rate_history_is_unavailable_without_a_retry() {
    for body in [
        "<html>502 Bad Gateway</html>",
        r#"{"reserve":"ResUsdc"}"#,
        r#"{"history":{}}"#,
    ] {
        let http = Arc::new(rated_http(Some(body.to_string())));
        let p = read_lending(&ctx_over(http.clone())).await;
        let usdc = p.borrowed[0].rates();
        assert_eq!(usdc.len(), 1, "{body}");
        assert_eq!(
            usdc.gaps(),
            &[(W24, RateGap::Unavailable), (W168, RateGap::Unavailable)],
            "{body}"
        );
        assert_eq!(usdc_history_calls(&http), 1, "{body}");
    }
}

#[tokio::test]
async fn a_permanent_rate_history_failure_is_unavailable_without_a_retry() {
    let http = Arc::new(rated_http(Some(usdc_rate_history())).on_err(
        Match::primary_contains(usdc_history_url()),
        || Error::Permanent {
            message: "HTTP 404".into(),
        },
    ));
    let p = read_lending(&ctx_over(http.clone())).await;
    assert_eq!(
        p.borrowed[0].rates().gaps(),
        &[(W24, RateGap::Unavailable), (W168, RateGap::Unavailable)]
    );
    assert_eq!(usdc_history_calls(&http), 1);
}

#[tokio::test]
async fn a_stale_rate_history_is_a_stale_point_gap() {
    let newest = NOW - MAX_RATE_POINT_AGE_SECS - 1;
    let p = read_lending(&rated_ctx(Some(usdc_rate_history_ending(newest)))).await;
    let usdc = p.borrowed[0].rates();
    assert_eq!(usdc.len(), 1, "only the instantaneous rate");
    assert_eq!(
        usdc.gaps(),
        &[(W24, RateGap::StalePoint), (W168, RateGap::StalePoint)]
    );
}

#[tokio::test]
async fn sparse_rate_history_omits_the_uncovered_window_only() {
    // Keep only the newest 30 hours: the 24h window is covered, the 7d window is not.
    let full = usdc_rate_history();
    let json: serde_json::Value = serde_json::from_str(&full).unwrap();
    let recent: Vec<serde_json::Value> = json["history"].as_array().unwrap()[..30].to_vec();
    let sparse = serde_json::json!({ "history": recent }).to_string();

    let p = read_lending(&rated_ctx(Some(sparse))).await;
    let usdc = p.borrowed[0].rates();
    assert!(usdc.get(RateBasis::Apy, W24).is_some());
    assert!(
        usdc.get(RateBasis::Apy, W168).is_none(),
        "an uncovered window is omitted, never filled from another"
    );
    assert_eq!(usdc.gaps(), &[(W168, RateGap::InsufficientCoverage)]);
}

// On-chain reading: when no history point describes the obligation as it stands now, the legs come
// from the account `state` and the market's reserve accounts.

const SOL_MINT: &str = "So11111111111111111111111111111111111111112";
const USDC_MINT: &str = "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v";
const OTHER_MINT: &str = "Es9vMFrzaCERmJfrF4H2FYD4KCoNkY11McCe8BenwNYB";
const RESERVE_DISCRIMINATOR: [u8; 8] = [43, 242, 204, 202, 26, 247, 59, 127];
const SF: u128 = 1 << 60;

const KLEND: &str = "KLend2g3cP87fffoy8q1mQqGKjrxjC8boSyAYavgmjD";

/// A klend `Reserve` account with only the fields the reading decodes set.
#[derive(Clone)]
struct ReserveFixture {
    owner: &'static str,
    slot: u64,
    market: &'static str,
    mint: &'static str,
    decimals: u64,
    available: u64,
    borrowed_sf: u128,
    price_sf: u128,
    price_ts: u64,
    cumulative_borrow_rate: u64,
    protocol_fees_sf: u128,
    collateral_supply: u64,
    len: usize,
}

impl ReserveFixture {
    fn bytes(&self) -> Vec<u8> {
        let mut d = vec![0u8; self.len];
        d[..8].copy_from_slice(&RESERVE_DISCRIMINATOR);
        d[16..24].copy_from_slice(&self.slot.to_le_bytes());
        d[32..64].copy_from_slice(&gluonscan_solana::pubkey_bytes(self.market).unwrap());
        d[128..160].copy_from_slice(&gluonscan_solana::pubkey_bytes(self.mint).unwrap());
        d[224..232].copy_from_slice(&self.available.to_le_bytes());
        d[232..248].copy_from_slice(&self.borrowed_sf.to_le_bytes());
        d[248..264].copy_from_slice(&self.price_sf.to_le_bytes());
        d[264..272].copy_from_slice(&self.price_ts.to_le_bytes());
        d[272..280].copy_from_slice(&self.decimals.to_le_bytes());
        d[296..304].copy_from_slice(&self.cumulative_borrow_rate.to_le_bytes());
        d[344..360].copy_from_slice(&self.protocol_fees_sf.to_le_bytes());
        d[2592..2600].copy_from_slice(&self.collateral_supply.to_le_bytes());
        d
    }
}

/// The SOL reserve owes depositors 1,000.25 SOL (900 available + 100.5 borrowed - 0.25 fees) against
/// 960.24 collateral shares, so 5 shares are 5.208333333 SOL, at $150. The USDC reserve's borrow
/// rate index is 1.00225x the one stored with the debt, so 200 USDC owed is 200.45, at $1.
fn onchain_reserves() -> [ReserveFixture; 2] {
    let sol = ReserveFixture {
        owner: KLEND,
        slot: 1000,
        market: MAIN_MARKET,
        mint: SOL_MINT,
        decimals: 9,
        available: 900_000_000_000,
        borrowed_sf: 100_500_000_000 * SF,
        price_sf: 150 * SF,
        price_ts: (NOW - 60) as u64,
        cumulative_borrow_rate: 1,
        protocol_fees_sf: 250_000_000 * SF,
        collateral_supply: 960_240_000_000,
        len: 8624,
    };
    let usdc = ReserveFixture {
        mint: USDC_MINT,
        decimals: 6,
        available: 1_000_000_000,
        borrowed_sf: 0,
        price_sf: SF,
        cumulative_borrow_rate: 1_002_250,
        protocol_fees_sf: 0,
        collateral_supply: 1_000_000_000,
        ..sol.clone()
    };
    [sol, usdc]
}

/// [`OBLIGATIONS`] after a transaction 10 minutes ago, newer than every history point.
fn moved() -> String {
    OBLIGATIONS.replace("1799827200", "1799999400")
}

fn with_mints(s: &str) -> String {
    base58_reserves(s)
        .replace("MINT_SOL", SOL_MINT)
        .replace("MINT_USDC", USDC_MINT)
}

fn account_json(bytes: &[u8]) -> String {
    owned_account_json(bytes, KLEND)
}

fn owned_account_json(bytes: &[u8], owner: &str) -> String {
    format!(
        r#"{{"data":["{}","base64"],"owner":"{owner}"}}"#,
        base64::engine::general_purpose::STANDARD.encode(bytes)
    )
}

/// A read over base58 reserves and real mints, the reserve accounts served on-chain in the order the
/// read requests them (SOL, then USDC).
fn onchain_ctx(
    obligations: &str,
    history: &str,
    reserves: &[ReserveFixture],
) -> (Arc<MockChainProvider>, Ctx) {
    let values: Vec<String> = reserves
        .iter()
        .map(|r| owned_account_json(&r.bytes(), r.owner))
        .collect();
    onchain_ctx_with(obligations, history, &format!("[{}]", values.join(",")))
}

fn onchain_ctx_with(
    obligations: &str,
    history: &str,
    accounts: &str,
) -> (Arc<MockChainProvider>, Ctx) {
    let http = MockHttp::new()
        .on(
            Match::primary_contains("/metrics/history"),
            with_mints(history),
        )
        .on(
            Match::primary_contains("/reserves/metrics"),
            with_mints(RESERVES),
        )
        .on(
            Match::primary_contains(MAIN_MARKET),
            with_mints(obligations),
        )
        .on(Match::primary_contains("kamino-market"), "[]");
    let rpc = Arc::new(
        MockChainProvider::new()
            .on(
                Match::method("getMultipleAccounts"),
                format!(
                    r#"{{"jsonrpc":"2.0","id":1,"result":{{"context":{{"slot":1}},"value":{accounts}}}}}"#
                ),
            )
            .on(Match::body_contains(SOL_MINT), mint_account(9))
            .on(Match::body_contains(USDC_MINT), mint_account(6)),
    );
    let cx = Ctx::new(Arc::new(http), Arc::new(MockClock(NOW))).with_rpc(rpc.clone());
    (rpc, cx)
}

fn multiple_accounts_calls(rpc: &MockChainProvider) -> usize {
    rpc.calls()
        .iter()
        .filter(|(m, _)| m == "getMultipleAccounts")
        .count()
}

fn assert_onchain_legs(p: &gluonscan_core::LendingPosition) {
    assert_eq!(p.supplied.len(), 1);
    let sol = &p.supplied[0];
    assert_eq!(sol.amount.token.symbol, "SOL");
    assert_eq!(
        sol.amount.amount,
        Decimal::from_str_exact("5.208333333").unwrap()
    );
    assert_eq!(
        sol.amount.usd.as_ref().unwrap().amount,
        Decimal::from_str_exact("781.24999995").unwrap()
    );
    assert!(sol.is_collateral);
    assert_eq!(p.borrowed.len(), 1);
    let usdc = &p.borrowed[0];
    assert_eq!(usdc.amount.token.symbol, "USDC");
    assert_eq!(
        usdc.amount.amount,
        Decimal::from_str_exact("200.45").unwrap()
    );
    assert_eq!(
        usdc.amount.usd.as_ref().unwrap().amount,
        Decimal::from_str_exact("200.45").unwrap()
    );
    // From the obligation's own refreshedStats (370 / 200), not a history point's (380 / 200).
    assert_eq!(
        p.health_factor,
        Some(Decimal::from_str_exact("1.85").unwrap())
    );
    assert_eq!(p.market_id.as_deref(), Some("ob1"));
}

async fn onchain_err(obligations: &str, reserves: &[ReserveFixture]) -> Error {
    read_err(&onchain_ctx(obligations, &live_point(LIVE_TS), reserves).1).await
}

fn assert_integrity(err: &Error, needle: &str) {
    assert!(
        matches!(err, Error::Integrity { message } if message.contains(needle)),
        "expected Integrity({needle}), got {err:?}"
    );
}

#[tokio::test]
async fn an_obligation_emptied_after_its_point_reads_no_reserve() {
    // Repaid and withdrawn after the newest point: the account holds no leg, so nothing is read.
    let emptied = moved()
        .replace(
            r#""depositedAmount":"5000000000""#,
            r#""depositedAmount":"0""#,
        )
        .replace("230584300921369395200000000", "0");
    let (rpc, cx) = onchain_ctx(&emptied, &live_point(LIVE_TS), &onchain_reserves());
    let p = read_lending(&cx).await;
    assert!(p.supplied.is_empty() && p.borrowed.is_empty());
    assert_eq!(multiple_accounts_calls(&rpc), 0);
}

#[tokio::test]
async fn a_reserve_account_of_another_size_fails_closed() {
    let [mut sol, usdc] = onchain_reserves();
    sol.len = 8616;
    assert_integrity(&onchain_err(&moved(), &[sol, usdc]).await, "known layout");
}

#[tokio::test]
async fn a_reserve_account_without_the_reserve_discriminator_fails_closed() {
    let [sol, usdc] = onchain_reserves();
    let mut bytes = sol.bytes();
    bytes[0] ^= 0xff;
    let accounts = format!("[{},{}]", account_json(&bytes), account_json(&usdc.bytes()));
    let (_, cx) = onchain_ctx_with(&moved(), &live_point(LIVE_TS), &accounts);
    assert_integrity(&read_err(&cx).await, "known layout");
}

#[tokio::test]
async fn a_missing_reserve_account_fails_closed() {
    let [sol, _] = onchain_reserves();
    let accounts = format!("[{},null]", account_json(&sol.bytes()));
    let (_, cx) = onchain_ctx_with(&moved(), &live_point(LIVE_TS), &accounts);
    assert_integrity(&read_err(&cx).await, "does not exist");
}

#[tokio::test]
async fn a_reserve_of_another_market_or_mint_fails_closed() {
    let [mut sol, usdc] = onchain_reserves();
    sol.market = OTHER_MARKET;
    assert_integrity(
        &onchain_err(&moved(), &[sol, usdc]).await,
        "belongs to market",
    );
    let [sol, mut usdc] = onchain_reserves();
    usdc.mint = OTHER_MINT;
    assert_integrity(
        &onchain_err(&moved(), &[sol, usdc]).await,
        "belongs to market",
    );
}

#[tokio::test]
async fn a_reserve_whose_decimals_differ_from_its_mint_fails_closed() {
    let [mut sol, usdc] = onchain_reserves();
    sol.decimals = 6;
    assert_integrity(&onchain_err(&moved(), &[sol, usdc]).await, "decimals");
}

#[tokio::test]
async fn a_zero_price_or_collateral_supply_fails_closed() {
    let [mut sol, usdc] = onchain_reserves();
    sol.price_sf = 0;
    assert_integrity(&onchain_err(&moved(), &[sol, usdc]).await, "zero price");
    let [mut sol, usdc] = onchain_reserves();
    sol.collateral_supply = 0;
    assert_integrity(
        &onchain_err(&moved(), &[sol, usdc]).await,
        "collateral supply",
    );
}

#[tokio::test]
async fn a_reserve_owing_more_fees_than_it_holds_fails_closed() {
    let [mut sol, usdc] = onchain_reserves();
    sol.protocol_fees_sf = 1_000_500_000_001 * SF;
    assert_integrity(&onchain_err(&moved(), &[sol, usdc]).await, "more fees");
}

#[tokio::test]
async fn a_reserve_price_older_than_the_on_chain_bound_fails_retryable() {
    let [mut sol, usdc] = onchain_reserves();
    sol.price_ts = (NOW - MAX_ONCHAIN_PRICE_AGE_SECS - 1) as u64;
    let err = onchain_err(&moved(), &[sol.clone(), usdc.clone()]).await;
    assert!(
        matches!(&err, Error::Transient { message, .. } if message.contains("oracle price")),
        "expected Transient(oracle price), got {err:?}"
    );
    assert!(err.is_retryable());
    sol.price_ts = (NOW - MAX_ONCHAIN_PRICE_AGE_SECS) as u64;
    let (_, cx) = onchain_ctx(&moved(), &live_point(LIVE_TS), &[sol, usdc]);
    read_lending(&cx).await;
}

#[tokio::test]
async fn a_reserve_price_timestamp_ahead_of_the_clock_fails_closed() {
    let [mut sol, usdc] = onchain_reserves();
    sol.price_ts = (NOW + 301) as u64;
    assert_integrity(
        &onchain_err(&moved(), &[sol.clone(), usdc.clone()]).await,
        "ahead of the clock",
    );
    sol.price_ts = u64::MAX;
    assert_integrity(
        &onchain_err(&moved(), &[sol.clone(), usdc.clone()]).await,
        "ahead of the clock",
    );
    // Within the drift a validator clock can show.
    sol.price_ts = (NOW + 300) as u64;
    let (_, cx) = onchain_ctx(&moved(), &live_point(LIVE_TS), &[sol, usdc]);
    read_lending(&cx).await;
}

#[tokio::test]
async fn a_borrow_rate_index_below_the_stored_one_fails_closed() {
    let [sol, mut usdc] = onchain_reserves();
    usdc.cumulative_borrow_rate = 999_999;
    assert_integrity(&onchain_err(&moved(), &[sol, usdc]).await, "below");
}

#[tokio::test]
async fn a_borrow_without_its_rate_index_fails_closed() {
    let no_rate = moved().replace(
        r#""cumulativeBorrowRateBsf":{"value":["1000000","0","0","0"]},"#,
        "",
    );
    assert_integrity(
        &onchain_err(&no_rate, &onchain_reserves()).await,
        "cumulativeBorrowRateBsf",
    );
    let zero_rate = moved().replace(r#"["1000000","0","0","0"]"#, r#"["0","0","0","0"]"#);
    assert_integrity(
        &onchain_err(&zero_rate, &onchain_reserves()).await,
        "zero borrow rate",
    );
}

#[tokio::test]
async fn on_chain_totals_must_agree_with_refreshed_stats() {
    // 781.25 vs 788.5: 0.92% apart, within the bound.
    let close = moved().replace(
        r#""userTotalDeposit":"781.25""#,
        r#""userTotalDeposit":"788.5""#,
    );
    let (_, cx) = onchain_ctx(&close, &live_point(LIVE_TS), &onchain_reserves());
    read_lending(&cx).await;
    // 781.25 vs 790: 1.1% apart, with every price fresh.
    let off = moved().replace(
        r#""userTotalDeposit":"781.25""#,
        r#""userTotalDeposit":"790""#,
    );
    assert_integrity(
        &onchain_err(&off, &onchain_reserves()).await,
        "deposits total",
    );
    let off = moved().replace(
        r#""userTotalBorrow":"200.45""#,
        r#""userTotalBorrow":"180""#,
    );
    assert_integrity(
        &onchain_err(&off, &onchain_reserves()).await,
        "borrows total",
    );
    let missing = moved().replace(r#","userTotalBorrow":"200.45""#, "");
    assert_integrity(
        &onchain_err(&missing, &onchain_reserves()).await,
        "userTotalBorrow",
    );
}

#[tokio::test]
async fn totals_off_refreshed_stats_at_an_aged_price_fail_retryable() {
    // The SOL price was last refreshed 3 minutes ago: the market may have moved since, so a gap is
    // not proof of a misread account.
    let [mut sol, usdc] = onchain_reserves();
    sol.price_ts = (NOW - MAX_FRESH_PRICE_AGE_SECS - 60) as u64;
    let off = moved().replace(
        r#""userTotalDeposit":"781.25""#,
        r#""userTotalDeposit":"790""#,
    );
    let err = onchain_err(&off, &[sol.clone(), usdc.clone()]).await;
    assert!(
        matches!(&err, Error::Transient { message, .. } if message.contains("deposits total")),
        "expected Transient(deposits total), got {err:?}"
    );
    // Exactly MAX_FRESH_PRICE_AGE_SECS old is still fresh.
    sol.price_ts = (NOW - MAX_FRESH_PRICE_AGE_SECS) as u64;
    assert_integrity(&onchain_err(&off, &[sol, usdc]).await, "deposits total");
}

#[tokio::test]
async fn a_reserve_account_not_owned_by_klend_fails_closed() {
    let [mut sol, usdc] = onchain_reserves();
    sol.owner = "11111111111111111111111111111111";
    assert_integrity(&onchain_err(&moved(), &[sol, usdc]).await, "not klend");
}

#[tokio::test]
async fn a_reserve_read_before_the_obligation_update_fails_retryable() {
    // The RPC node is behind the API's: it has not seen the transaction that refreshed this reserve.
    let [sol, mut usdc] = onchain_reserves();
    usdc.slot = 999;
    let err = onchain_err(&moved(), &[sol, usdc]).await;
    assert!(
        matches!(&err, Error::Transient { message, .. } if message.contains("predates")),
        "expected Transient(predates), got {err:?}"
    );
    let no_slot = moved().replace(r#","slot":"1000""#, "");
    assert_integrity(
        &onchain_err(&no_slot, &onchain_reserves()).await,
        "lastUpdate.slot",
    );
}

#[tokio::test]
async fn refreshed_stats_equal_to_the_stored_values_fail_retryable() {
    // The API served the USD totals the program stored at the last transaction instead of refreshing
    // them: 781.24999995 and 200.45, as 2^60-scaled values.
    let frozen = moved()
        .replace(
            r#""depositedValueSf":"864691128455135232000""#,
            r#""depositedValueSf":"900719925416453124769""#,
        )
        .replace(
            r#""borrowedAssetsMarketValueSf":"230584300921369395200""#,
            r#""borrowedAssetsMarketValueSf":"231103115598442476339""#,
        )
        .replace(
            r#""userTotalDeposit":"781.25""#,
            r#""userTotalDeposit":"781.24999995""#,
        );
    let err = onchain_err(&frozen, &onchain_reserves()).await;
    assert!(
        matches!(&err, Error::Transient { message, .. } if message.contains("as of its last update")),
        "expected Transient(frozen stats), got {err:?}"
    );
    // The market moved 4% since the transaction, so the stored totals also miss the legs at fresh
    // prices: still retryable, not a misread account.
    let moved_market = frozen
        .replace(
            r#""depositedValueSf":"900719925416453124769""#,
            r#""depositedValueSf":"864691128455135232000""#,
        )
        .replace(
            r#""userTotalDeposit":"781.24999995""#,
            r#""userTotalDeposit":"750""#,
        );
    let err = onchain_err(&moved_market, &onchain_reserves()).await;
    assert!(
        matches!(&err, Error::Transient { message, .. } if message.contains("as of its last update")),
        "expected Transient(frozen stats), got {err:?}"
    );
}

#[tokio::test]
async fn a_deposit_worth_under_one_base_unit_is_not_a_leg() {
    // One share is worth under one lamport after a loss socialized across depositors.
    let [mut sol, usdc] = onchain_reserves();
    sol.available = 1;
    sol.borrowed_sf = 0;
    sol.protocol_fees_sf = 0;
    sol.collateral_supply = 10_000_000_000;
    let no_deposit = moved().replace(
        r#""userTotalDeposit":"781.25""#,
        r#""userTotalDeposit":"0""#,
    );
    let (_, cx) = onchain_ctx(&no_deposit, &live_point(LIVE_TS), &[sol, usdc]);
    let p = read_lending(&cx).await;
    assert!(p.supplied.is_empty());
    assert_eq!(p.borrowed.len(), 1);
}

#[tokio::test]
async fn a_leg_whose_value_overflows_fails_closed() {
    let [mut sol, usdc] = onchain_reserves();
    sol.price_sf = u128::MAX;
    assert_integrity(&onchain_err(&moved(), &[sol, usdc]).await, "overflows");
}

#[tokio::test]
async fn an_obligation_without_refreshed_stats_fails_closed() {
    let no_stats = moved().replace(r#""refreshedStats":{"#, r#""refreshedStatz":{"#);
    assert_integrity(
        &onchain_err(&no_stats, &onchain_reserves()).await,
        "no `refreshedStats`",
    );
}

#[tokio::test]
async fn unreadable_account_legs_fail_closed() {
    for (from, to, needle) in [
        (
            r#""depositedAmount":"5000000000""#,
            r#""depositedAmount":"5e9""#,
            "/depositedAmount",
        ),
        (
            r#""depositReserve":"ResSoL","#,
            r#""depositReservez":"ResSoL","#,
            "/depositReserve",
        ),
        (
            r#""borrowReserve":"ResUsdc","#,
            r#""borrowReservez":"ResUsdc","#,
            "/borrowReserve",
        ),
        (
            r#"["1000000","0","0","0"]"#,
            r#"["1000000","0","0"]"#,
            "4 limbs",
        ),
        (
            r#"["1000000","0","0","0"]"#,
            r#"["1000000","0","0","x"]"#,
            "4 limbs",
        ),
    ] {
        let broken = base58_reserves(&moved()).replace(from, to);
        assert_ne!(
            broken,
            base58_reserves(&moved()),
            "{from} not in the fixture"
        );
        assert_integrity(&onchain_err(&broken, &onchain_reserves()).await, needle);
    }
}

#[tokio::test]
async fn refreshed_stats_within_a_millionth_of_the_stored_values_read_as_frozen() {
    // The stored totals read back as 781.249999949999 and 200.449999999999 (12 digits, floored).
    let stored = moved()
        .replace(
            r#""depositedValueSf":"864691128455135232000""#,
            r#""depositedValueSf":"900719925416453124769""#,
        )
        .replace(
            r#""borrowedAssetsMarketValueSf":"230584300921369395200""#,
            r#""borrowedAssetsMarketValueSf":"231103115598442476339""#,
        );
    let at_tolerance = stored.replace(
        r#""userTotalDeposit":"781.25""#,
        r#""userTotalDeposit":"781.250000949999""#,
    );
    let err = onchain_err(&at_tolerance, &onchain_reserves()).await;
    assert!(
        matches!(&err, Error::Transient { message, .. } if message.contains("as of its last update")),
        "expected Transient(frozen stats), got {err:?}"
    );
    let past_tolerance = stored.replace(
        r#""userTotalDeposit":"781.25""#,
        r#""userTotalDeposit":"781.250000950000""#,
    );
    let (_, cx) = onchain_ctx(&past_tolerance, &live_point(LIVE_TS), &onchain_reserves());
    assert_onchain_legs(&read_lending(&cx).await);
}

#[tokio::test]
async fn a_transaction_at_the_point_timestamp_is_described_by_the_point() {
    // The newest point (07:30:00) already holds a transaction stamped that same second.
    let at_point = OBLIGATIONS.replace("1799827200", "1799998200");
    let (rpc, cx) = onchain_ctx(&at_point, &live_point(LIVE_TS), &onchain_reserves());
    let p = read_lending(&cx).await;
    assert_eq!(
        p.health_factor,
        Some(Decimal::from_str_exact("1.9").unwrap()),
        "from the point"
    );
    assert_eq!(multiple_accounts_calls(&rpc), 0);
    let after_point = OBLIGATIONS.replace("1799827200", "1799998201");
    let (rpc, cx) = onchain_ctx(&after_point, &live_point(LIVE_TS), &onchain_reserves());
    assert_onchain_legs(&read_lending(&cx).await);
    assert_eq!(multiple_accounts_calls(&rpc), 1);
}
