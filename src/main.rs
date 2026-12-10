mod config;
mod help;
mod trade;

use chrono::{Local, Utc};
use config::Config;
use std::time::Duration;
use tokio::{task::JoinHandle, time::sleep};
use trade::Trader;

const MINUTE_MS: i64 = 60_000;

/// 预加载已收盘分钟线，并持续推进均线窗口和交易任务。
async fn run(config: Config) -> Result<(), String> {
    // step.1 建立实盘连接，确认账户模式并填满所有均线所需的收盘价窗口。
    println!("[{}] bou 实盘程序启动", Local::now());
    println!(
        "配置: symbol={}, quantity={}, base_fangda={}, periods={:?}, rate={}, longest_ma_rate_enabled={}, max_buy_add_price={}, min_sell_add_price={}, cooldown_minutes={}",
        config.symbol,
        config.quantity,
        config.base_fangda,
        config.periods,
        config.rate,
        config.longest_ma_rate_enabled,
        config.max_buy_add_price,
        config.min_sell_add_price,
        config.cooldown_minutes,
    );
    // 读取合约账户的 API 凭据。
    let (key, secret) = help::help_read_keyfile(&config.keyfile)?;
    // 创建官方实盘 REST 客户端，行情和交易共用连接。
    let client = help::help_official_client(key, secret)?;
    let trader = Trader::new(config, client.clone()).await?;
    let config = &trader.config;
    let length = *config.periods.last().expect("已校验均线周期");
    let mut next_open = Utc::now().timestamp_millis().div_euclid(MINUTE_MS) * MINUTE_MS;
    let start = next_open - length as i64 * MINUTE_MS;
    // 分页读取连续分钟线作为均线初始窗口。
    let mut prices = help::help_history(&client, &config.symbol, start, length).await?;
    // 根据启动时的收盘价窗口初始化各周期的滚动总和。
    let mut period_sums = help::help_initial_period_sums(&config.periods, &prices);
    let mut worker = None;

    // step.2 按每分钟第 5 秒更新已收盘行情，在独立任务检查交易。
    loop {
        let now = Utc::now().timestamp_millis();
        let mut tick = now.div_euclid(MINUTE_MS) * MINUTE_MS + 5_000;
        if tick <= now {
            tick += MINUTE_MS;
        }
        sleep(Duration::from_millis((tick - now) as u64)).await;
        let closed_open = tick - 5_000 - MINUTE_MS;
        // step.2.1 按时间补齐当前窗口，确保重试和启动跨分钟时行情仍连续。
        while next_open <= closed_open {
            // 获取目标分钟的收盘价，连续三次失败时结束进程。
            let close = help::help_close_with_retry(&client, &config.symbol, next_open).await?;
            // 用新收盘价和即将离开各周期窗口的旧价格更新滚动总和。
            help::help_update_period_sums(&mut period_sums, &config.periods, &prices, close);
            prices.pop_front();
            prices.push_back(close);
            next_open += MINUTE_MS;
        }
        let current_close = *prices.back().expect("历史行情窗口已填充");
        let one_minute_average = config
            .periods
            .iter()
            .position(|period| *period == 1)
            .map(|index| period_sums[index])
            .unwrap_or(current_close);
        let longest_average = period_sums.last().expect("均线周期已校验")
            / *config.periods.last().expect("均线周期已校验") as f64;
        println!(
            "[{}] 分钟行情更新: close={}, 1分钟均线={}, 最大周期{}分钟均线={}",
            Local::now(),
            current_close,
            one_minute_average,
            config.periods.last().expect("均线周期已校验"),
            longest_average,
        );
        // step.2.2 在避免交易检查重叠的前提下，用最新窗口触发本分钟交易。
        if let Some(handle) = worker.take() {
            let handle: JoinHandle<Result<(), String>> = handle;
            if !handle.is_finished() {
                worker = Some(handle);
                continue;
            }
            handle.await.map_err(|_| "交易任务异常退出".to_string())??;
        }
        let trader = trader.clone();
        let snapshot = period_sums.clone();
        worker = Some(tokio::spawn(async move {
            trader.judge_trade(&snapshot, tick).await
        }));
    }
}

/// 从启动参数读取配置并启动实盘程序。
#[tokio::main]
async fn main() -> Result<(), String> {
    let path = std::env::args().nth(1).unwrap_or_else(|| "bou.conf".into());
    run(Config::load(&path)?).await
}
