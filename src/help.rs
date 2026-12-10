use crate::{config::Config, MINUTE_MS};
use binance_sdk::{
    config::ConfigurationRestApi,
    derivatives_trading_usds_futures::{
        rest_api::{
            KlineCandlestickDataIntervalEnum, KlineCandlestickDataItemInner,
            KlineCandlestickDataParams, PositionInformationV3Params, RestApi,
            SymbolOrderBookTickerParams, SymbolOrderBookTickerResponse, SymbolPriceTickerV2Params,
            SymbolPriceTickerV2Response,
        },
        DerivativesTradingUsdsFuturesRestApi,
    },
};
use chrono::Local;
use rust_decimal::Decimal;
use std::{collections::VecDeque, fs, path::Path, time::Duration};
use tokio::time::sleep;

/// 创建连接到币安实盘的 REST 客户端，重试次数由业务控制。
pub fn help_official_client(api_key: String, api_secret: String) -> Result<RestApi, String> {
    let config = ConfigurationRestApi::builder()
        .api_key(api_key)
        .api_secret(api_secret)
        .timeout(5_000u64)
        .retries(0u32)
        .build()
        .map_err(|error| format!("创建 Binance 官方 SDK 配置失败: {error}"))?;
    Ok(DerivativesTradingUsdsFuturesRestApi::production(config))
}

/// 读取 keyfile 的 API key 和 secret。
pub fn help_read_keyfile(path: &Path) -> Result<(String, String), String> {
    let text = fs::read_to_string(path).map_err(|e| format!("读取 keyfile 失败: {e}"))?;
    let mut lines = text.lines().map(str::trim).filter(|v| !v.is_empty());
    let key = lines.next().ok_or("keyfile 缺少 API key")?.to_string();
    let secret = lines.next().ok_or("keyfile 缺少 secret")?.to_string();
    Ok((key, secret))
}

/// 读取实盘配置中的键值对并保留行号信息。
pub fn help_read_config(path: &str) -> Result<Vec<(String, String)>, String> {
    let text = fs::read_to_string(path).map_err(|error| format!("读取 {path} 失败: {error}"))?;
    text.lines()
        .enumerate()
        .filter_map(|(index, line)| {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                return None;
            }
            Some(
                line.split_once('=')
                    .map(|(key, value)| (key.trim().to_lowercase(), value.trim().to_string()))
                    .ok_or_else(|| format!("配置第 {} 行缺少等号", index + 1)),
            )
        })
        .collect()
}

/// 将带单位的配置周期换算成分钟。
fn help_period(value: &str) -> Result<usize, String> {
    let value = value.trim().to_ascii_lowercase();
    let scale = match value.as_bytes().last() {
        Some(b'm') => 1,
        Some(b'h') => 60,
        Some(b'd') => 1440,
        Some(b'w') => 10080,
        _ => return Err(format!("周期必须使用 m/h/d/w 格式: {value}")),
    };
    value[..value.len() - 1]
        .parse::<usize>()
        .ok()
        .and_then(|count| count.checked_mul(scale))
        .ok_or_else(|| format!("无效周期: {value}"))
}

/// 将单个配置字段写入实盘策略设置。
pub fn help_apply_config(config: &mut Config, key: &str, value: &str) -> Result<(), String> {
    // step.1 解析启动路径、交易对以及单笔委托数量。
    let number = || value.parse::<f64>().map_err(|e| e.to_string());
    match key {
        "keyfile" => config.keyfile = value.into(),
        "symbol" => config.symbol = value.to_ascii_uppercase(),
        "quantity" | "base_quantity" | "单次交易的基础数量" => config.quantity = number()?,
        "base_fangda" | "fangda" | "base_multiplier" | "放大倍数" => {
            config.base_fangda = number()?
        }
        "state_file" => config.state_file = value.into(),
        // step.2 解析均线条件、加仓限价与冷却时长。
        "moving_averages" | "periods" => {
            // 将各条均线统一换算成分钟。
            config.periods = value
                .split(',')
                .map(help_period)
                .collect::<Result<_, _>>()?;
        }
        "rate" | "add_rate" | "补仓率" => config.rate = number()?,
        "longest_ma_rate_enabled" => {
            config.longest_ma_rate_enabled = value.parse::<bool>().map_err(|e| e.to_string())?;
        }
        "max_buy_add_price" => config.max_buy_add_price = number()?,
        "min_sell_add_price" => config.min_sell_add_price = number()?,
        "cooldown" | "cooldown_minutes" | "间隔冷却时间" => {
            // 兼容数字分钟数和原配置的带单位时长。
            config.cooldown_minutes = value.parse().or_else(|_| help_period(value))?;
        }
        _ => return Err("未知字段".into()),
    }
    Ok(())
}

/// 按测试程序的净持仓阈值计算本次实盘交易数量。
pub fn help_execute_quantity(base: f64, multiplier: f64, position: f64, sell: bool) -> f64 {
    let threshold = base * multiplier * 2.0;
    if (position > threshold && sell) || (position < -threshold && !sell) {
        base * multiplier
    } else {
        base
    }
}

/// 请求一页已收盘分钟线并确认时间和价格连续有效。
async fn help_kline_page(
    client: &RestApi,
    symbol: &str,
    start: i64,
    count: u16,
) -> Result<Vec<f64>, String> {
    // step.1 按目标开盘时间与结束时间请求已收盘区间。
    let end = start + i64::from(count) * MINUTE_MS - 1;
    let params = KlineCandlestickDataParams::builder(
        symbol.to_string(),
        KlineCandlestickDataIntervalEnum::Interval1m,
    )
    .start_time(start)
    .end_time(end)
    .limit(i64::from(count))
    .build()
    .map_err(|error| error.to_string())?;
    let rows = client
        .kline_candlestick_data(params)
        .await
        .map_err(|error| error.to_string())?
        .data()
        .await
        .map_err(|error| error.to_string())?;
    if rows.len() != usize::from(count) {
        return Err(format!(
            "从 {start} 起应有 {count} 根 K 线，实际收到 {}",
            rows.len()
        ));
    }
    // step.2 校验每根 K 线对应的分钟和收盘价。
    rows.into_iter()
        .enumerate()
        .map(|(index, row)| {
            let expected = start + index as i64 * MINUTE_MS;
            use KlineCandlestickDataItemInner::{Integer, String as Text};
            match (row.first(), row.get(4), row.get(6)) {
                (Some(Integer(open)), Some(Text(close)), Some(Integer(end)))
                    if *open == expected && *end == expected + MINUTE_MS - 1 =>
                {
                    close.as_str()
                }
                _ => return Err(format!("分钟 {expected} 的 K 线时间或收盘字段无效")),
            }
            .parse::<f64>()
            .ok()
            .filter(|price| price.is_finite() && *price > 0.0)
            .ok_or_else(|| format!("分钟 {expected} 的收盘价无效"))
        })
        .collect()
}

/// 分页填充最长均线所需的历史分钟收盘价。
pub async fn help_history(
    client: &RestApi,
    symbol: &str,
    mut start: i64,
    length: usize,
) -> Result<VecDeque<f64>, String> {
    let mut prices = VecDeque::with_capacity(length);
    while prices.len() < length {
        let count = (length - prices.len()).min(1000) as u16;
        // 以时间顺序取下一批收盘价，保持窗口连续。
        prices.extend(help_kline_page(client, symbol, start, count).await?);
        println!(
            "[{}] 历史行情加载进度: {}/{} 根分钟线",
            Local::now(),
            prices.len(),
            length,
        );
        start += i64::from(count) * MINUTE_MS;
        if prices.len() < length {
            sleep(Duration::from_millis(100)).await;
        }
    }
    Ok(prices)
}

/// 按初始收盘价窗口计算每个均线周期的滚动总和。
pub fn help_initial_period_sums(periods: &[usize], prices: &VecDeque<f64>) -> Vec<f64> {
    periods
        .iter()
        .map(|period| prices.iter().rev().take(*period).sum())
        .collect()
}

/// 将新收盘价加入各周期总和，并移除即将离开对应窗口的旧价格。
pub fn help_update_period_sums(
    sums: &mut [f64],
    periods: &[usize],
    prices: &VecDeque<f64>,
    new_close: f64,
) {
    for (sum, period) in sums.iter_mut().zip(periods) {
        *sum += new_close;
        if prices.len() >= *period {
            *sum -= prices[prices.len() - period];
        }
    }
}

/// 读取目标分钟的收盘价，失败后最多再试两次。
pub async fn help_close_with_retry(
    client: &RestApi,
    symbol: &str,
    open: i64,
) -> Result<f64, String> {
    for attempt in 1..=3 {
        // 获取同一根目标分钟线，避免跨分钟重试读错数据。
        match help_kline_page(client, symbol, open, 1).await {
            Ok(prices) => return Ok(prices[0]),
            Err(error) if attempt == 3 => {
                return Err(format!("连续三次获取 {symbol} K 线失败: {error}"))
            }
            Err(error) => eprintln!("第 {attempt} 次获取 {symbol} K 线失败: {error}"),
        }
        sleep(Duration::from_secs(10)).await;
    }
    unreachable!("三次尝试均已处理")
}

/// 查询当前合约的最新价及双向持仓净差额。
pub async fn help_market_snapshot(client: &RestApi, symbol: &str) -> Result<(f64, f64), String> {
    // step.1 获取当前最新成交价，拒绝无效行情。
    let params = SymbolPriceTickerV2Params::builder()
        .symbol(symbol.to_string())
        .build()
        .map_err(|error| error.to_string())?;
    let ticker = client
        .symbol_price_ticker_v2(params)
        .await
        .map_err(|error| error.to_string())?
        .data()
        .await
        .map_err(|error| error.to_string())?;
    let price = match ticker {
        SymbolPriceTickerV2Response::SymbolPriceTickerV2Response1(ticker)
            if ticker.symbol.as_deref() == Some(symbol) =>
        {
            ticker.price
        }
        _ => None,
    }
    .and_then(|price| price.parse::<f64>().ok())
    .filter(|price| price.is_finite() && *price > 0.0)
    .ok_or("最新价无效")?;

    // step.2 用多仓绝对数量减去空仓绝对数量，识别主导持仓。
    let params = PositionInformationV3Params::builder()
        .symbol(symbol.to_string())
        .build()
        .map_err(|error| error.to_string())?;
    let positions = client
        .position_information_v3(params)
        .await
        .map_err(|error| error.to_string())?
        .data()
        .await
        .map_err(|error| error.to_string())?;
    let mut net = 0.0;
    for position in positions {
        if position.symbol.as_deref() != Some(symbol) {
            return Err("持仓数据无效".into());
        }
        let quantity = position
            .position_amt
            .and_then(|amount| amount.parse::<f64>().ok())
            .filter(|amount| amount.is_finite())
            .ok_or("持仓数量无效")?
            .abs();
        match position.position_side.as_deref() {
            Some("LONG") => net += quantity,
            Some("SHORT") => net -= quantity,
            _ => return Err("持仓不是双向模式".into()),
        }
    }
    Ok((price, net))
}

/// 获取指定方向的最佳被动报价，并校验交易对及十进制价格。
pub async fn help_passive_price(
    client: &RestApi,
    symbol: &str,
    buy: bool,
) -> Result<Decimal, String> {
    // step.1 获取指定交易对的最佳买卖报价。
    let params = SymbolOrderBookTickerParams::builder()
        .symbol(symbol.to_string())
        .build()
        .map_err(|error| error.to_string())?;
    let ticker = client
        .symbol_order_book_ticker(params)
        .await
        .map_err(|error| error.to_string())?
        .data()
        .await
        .map_err(|error| error.to_string())?;

    // step.2 买单采用买一价，卖单采用卖一价，保留报价精度。
    let price = match ticker {
        SymbolOrderBookTickerResponse::SymbolOrderBookTickerResponse1(ticker)
            if ticker.symbol.as_deref() == Some(symbol) =>
        {
            if buy {
                ticker.bid_price
            } else {
                ticker.ask_price
            }
        }
        _ => None,
    };
    price
        .as_deref()
        .and_then(|price| Decimal::from_str_exact(price).ok())
        .filter(|price| *price > Decimal::ZERO)
        .ok_or_else(|| "盘口价格无效".into())
}

/// 从磁盘读取指定交易对的最近一次委托时间。
pub fn help_read_last_trade(path: &Path, symbol: &str) -> Result<Option<i64>, String> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("读取冷却记录失败: {error}")),
    };
    let (saved_symbol, timestamp) = text.trim().split_once(' ').ok_or("冷却记录格式无效")?;
    if saved_symbol != symbol {
        return Err(format!(
            "冷却记录属于 {saved_symbol}，请为 {symbol} 指定独立的 state_file"
        ));
    }
    let timestamp = timestamp.parse::<i64>().map_err(|_| "冷却记录时间无效")?;
    Ok(Some(timestamp).filter(|value| *value > 0))
}

/// 原子保存最近委托时间，供进程重启后继续执行冷却。
pub fn help_write_last_trade(path: &Path, symbol: &str, time: Option<i64>) -> Result<(), String> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty());
    if let Some(parent) = parent {
        fs::create_dir_all(parent).map_err(|error| format!("创建冷却记录目录失败: {error}"))?;
    }
    let temp = path.with_extension("state.tmp");
    fs::write(&temp, format!("{symbol} {}\n", time.unwrap_or(0)))
        .and_then(|()| fs::rename(&temp, path))
        .map_err(|error| format!("保存冷却记录失败: {error}"))
}
