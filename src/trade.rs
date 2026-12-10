use crate::{config::Config, help, MINUTE_MS};
use binance_sdk::{
    derivatives_trading_usds_futures::rest_api::{
        GetCurrentPositionModeParams, NewOrderParams, NewOrderSideEnum, NewOrderTimeInForceEnum,
        NewOrderTypeEnum, RestApi,
    },
    errors::ConnectorError,
};
use chrono::{Local, Utc};
use rust_decimal::Decimal;
use std::{sync::Arc, time::Duration};
use tokio::{sync::Mutex, time::sleep};

/// 表示均线策略生成的买卖方向。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Side {
    Buy,
    Sell,
}

/// 保存最近委托时间和当前进程已确认的委托次数。
struct TradeState {
    last_trade: Option<i64>,
    count: u64,
}

/// 根据最新行情与双向持仓生成并执行 GTX 委托。
#[derive(Clone)]
pub struct Trader {
    pub config: Config,
    client: RestApi,
    state: Arc<Mutex<TradeState>>,
}

impl Trader {
    /// 确认账户处于双向持仓并恢复跨进程的冷却时间。
    pub async fn new(config: Config, client: RestApi) -> Result<Self, String> {
        let mode = client
            .get_current_position_mode(GetCurrentPositionModeParams::default())
            .await
            .map_err(|error| format!("读取持仓模式失败: {error}"))?
            .data()
            .await
            .map_err(|error| format!("解析持仓模式失败: {error}"))?;
        if mode.dual_side_position != Some(true) {
            return Err("账户需要启用双向持仓模式".into());
        }
        // 读取上个进程已记录的委托时间，以延续冷却。
        let last_trade = help::help_read_last_trade(&config.state_file, &config.symbol)?;
        Ok(Self {
            config,
            client,
            state: Arc::new(Mutex::new(TradeState {
                last_trade,
                count: 0,
            })),
        })
    }

    /// 在收盘后第 35 秒附近检查均线条件并提交 GTX 委托。
    pub async fn judge_trade(&self, period_sums: &[f64], tick: i64) -> Result<(), String> {
        // step.1 跳过冷却中的交易，在本分钟第 35 秒读取策略所需行情。
        let mut state = self.state.lock().await;
        let now = Utc::now().timestamp_millis();
        if state
            .last_trade
            .is_some_and(|last| now - last < self.config.cooldown_minutes as i64 * MINUTE_MS)
        {
            return Ok(());
        }
        let wait = (tick + 30_000 - now).max(0);
        sleep(Duration::from_millis(wait as u64)).await;

        // step.2 按实时成交价和多空净持仓判定信号。
        // 读取该合约的最新价和多空持仓差额。
        let (price, position) =
            match help::help_market_snapshot(&self.client, &self.config.symbol).await {
                Ok(snapshot) => snapshot,
                Err(error) => {
                    eprintln!("读取交易行情失败: {error}");
                    return Ok(());
                }
            };
        let Some(side) = judge_average(period_sums, price, position, &self.config) else {
            return Ok(());
        };
        if !judge_add_price(side, position, price, &self.config) {
            return Ok(());
        }
        // step.3 以最新盘口提交被动限价委托，并记录结果和冷却状态。
        self.trade(side, price, position, &mut state).await
    }

    /// 使用盘口挂出固定数量的 GTX 单并更新委托记录。
    async fn trade(
        &self,
        side: Side,
        current_price: f64,
        current_position: f64,
        state: &mut TradeState,
    ) -> Result<(), String> {
        // step.1 根据交易方向选择被动盘口价格与双向持仓方向。
        let symbol = &self.config.symbol;
        let (side_value, position_side) = match side {
            Side::Buy => (NewOrderSideEnum::Buy, "LONG"),
            Side::Sell => (NewOrderSideEnum::Sell, "SHORT"),
        };
        // 获取该方向的被动挂单价并保留交易所返回的十进制精度。
        let price = match help::help_passive_price(&self.client, symbol, side == Side::Buy).await {
            Ok(price) => price,
            Err(error) => {
                eprintln!("获取 {symbol} 盘口失败: {error}");
                return Ok(());
            }
        };
        // 按净持仓是否超过反向方向阈值，计算本次委托数量。
        let trade_quantity = help::help_execute_quantity(
            self.config.quantity,
            self.config.base_fangda,
            current_position,
            matches!(side, Side::Sell),
        );
        let quantity = Decimal::try_from(trade_quantity)
            .ok()
            .filter(|quantity| *quantity > Decimal::ZERO)
            .ok_or("交易数量无法表示为有效的十进制数")?;

        // step.2 构造 GTX 委托并持久化请求时间，避免未知回报导致重复下单。
        let timestamp = Utc::now().timestamp_millis();
        let order = NewOrderParams::builder(symbol.clone(), side_value, NewOrderTypeEnum::Limit)
            .position_side(position_side.to_string())
            .time_in_force(NewOrderTimeInForceEnum::Gtx)
            .quantity(quantity)
            .price(price)
            .new_client_order_id(format!("bou-{timestamp}"))
            .build()
            .map_err(|error| format!("构造 GTX 委托失败: {error}"))?;
        // 在发送委托前记录时间，使进程重启后仍遵守冷却。
        help::help_write_last_trade(&self.config.state_file, symbol, Some(timestamp))?;
        let previous = state.last_trade;
        state.last_trade = Some(timestamp);

        // step.3 确认委托后计数，明确的 GTX 拒单恢复之前的冷却记录。
        let result = match self.client.new_order(order).await {
            Ok(response) => response.data().await.map_err(Into::into),
            Err(error) => Err(error),
        };
        match result {
            Ok(response) if response.order_id.is_some_and(|id| id > 0) => {
                state.count += 1;
                println!(
                    "[{}] 执行第{}次交易({side:?}) {symbol}，当前价格{current_price}，挂单价格{price}，交易数量{}，持仓净额{current_position}，订单{:?}",
                    Local::now(), state.count, trade_quantity, response.order_id
                );
            }
            Err(error)
                if matches!(
                    error.downcast_ref::<ConnectorError>(),
                    Some(ConnectorError::BadRequestError {
                        code: Some(-5022),
                        ..
                    }) | Some(ConnectorError::ConnectorClientError {
                        code: Some(-5022),
                        ..
                    })
                ) =>
            {
                // GTX 穿价拒单明确未被接收，恢复原冷却状态。
                help::help_write_last_trade(&self.config.state_file, symbol, previous)?;
                state.last_trade = previous;
                eprintln!("{symbol} GTX 穿价拒单，下个交易检查周期重新判断: {error}");
            }
            Ok(_) => eprintln!("{symbol} GTX 委托回报缺少订单号，订单标识 bou-{timestamp}"),
            Err(error) => eprintln!("{symbol} GTX 委托未确认，订单标识 bou-{timestamp}: {error}"),
        }
        Ok(())
    }
}

/// 检查最新价格相对全部均线与最长均线阈值的位置。
fn judge_average(period_sums: &[f64], price: f64, position: f64, config: &Config) -> Option<Side> {
    // step.1 将已维护的各周期滚动总和换算为均价。
    let averages: Vec<f64> = config
        .periods
        .iter()
        .zip(period_sums)
        .map(|(period, sum)| sum / *period as f64)
        .collect();
    let longest = *averages.last()?;

    // step.2 启用最长均线阈值时，沿用回测对净持仓数量的处理。
    let deviation = if config.longest_ma_rate_enabled {
        let rate = config.rate * position.abs().max(1.0).sqrt();
        if rate >= 1.0 {
            0.99
        } else {
            rate
        }
    } else {
        0.0
    };

    // step.3 价格严格低于或高于所有均线时才产生方向信号。
    if price < longest * (1.0 - deviation) && averages.iter().all(|average| price < *average) {
        Some(Side::Buy)
    } else if price > longest * (1.0 + deviation) && averages.iter().all(|average| price > *average)
    {
        Some(Side::Sell)
    } else {
        None
    }
}

/// 按净持仓方向限制下一笔交易，并检查回测的同向加仓价格上限或下限。
fn judge_add_price(side: Side, position: f64, price: f64, config: &Config) -> bool {
    match side {
        Side::Buy if position > 0.0 => price <= config.max_buy_add_price,
        Side::Sell if position < 0.0 => price >= config.min_sell_add_price,
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use binance_sdk::config::ConfigurationRestApi;
    use std::{
        io::{BufRead, BufReader, Read, Write},
        net::{TcpListener, TcpStream},
        thread,
    };

    /// 读取模拟服务器收到的请求行和表单，用于断言 SDK 的签名和订单参数。
    fn read_request(stream: &mut TcpStream) -> (String, String) {
        // step.1 读取请求行和头部，确定表单长度。
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let request = line.trim().to_owned();
        let mut length = 0;
        loop {
            line.clear();
            assert_ne!(reader.read_line(&mut line).unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                if name.eq_ignore_ascii_case("content-length") {
                    length = value.trim().parse().unwrap();
                }
            }
        }
        // step.2 按声明长度读取表单。
        let mut body = vec![0; length];
        reader.read_exact(&mut body).unwrap();
        (request, String::from_utf8(body).unwrap())
    }

    /// 通过本地 HTTP 回报验证官方 SDK 的行情解析、GTX 签名参数与拒单恢复。
    #[tokio::test]
    async fn sdk_gtx_rejection_restores_cooldown() {
        // step.1 构造行情与持仓回报，并在下单时返回明确的 GTX 穿价拒单。
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base_path = format!("http://{}", listener.local_addr().unwrap());
        let state_dir =
            std::env::temp_dir().join(format!("bou-sdk-{}", listener.local_addr().unwrap().port()));
        let server = thread::spawn(move || {
            let replies = [
                ("/fapi/v1/positionSide/dual", r#"{"dualSidePosition":true}"#),
                (
                    "/fapi/v1/klines",
                    r#"[[60000,"100","100","100","100","1",119999,"100",1,"1","100","0"]]"#,
                ),
                (
                    "/fapi/v2/ticker/price",
                    r#"{"symbol":"ETHUSDC","price":"90.12"}"#,
                ),
                (
                    "/fapi/v3/positionRisk",
                    r#"[{"symbol":"ETHUSDC","positionSide":"SHORT","positionAmt":"-0.02"}]"#,
                ),
                (
                    "/fapi/v1/ticker/bookTicker",
                    r#"{"symbol":"ETHUSDC","bidPrice":"90.11","askPrice":"90.13"}"#,
                ),
                (
                    "/fapi/v1/order",
                    r#"{"code":-5022,"msg":"Post-only order rejected"}"#,
                ),
            ];
            for (path, reply) in replies {
                let (mut stream, _) = listener.accept().unwrap();
                let (request, body) = read_request(&mut stream);
                assert!(request.contains(path), "{request}");
                let status = if path == "/fapi/v1/order" {
                    assert!(request.starts_with("POST "));
                    let payload = format!("{request} {body}");
                    for field in [
                        "symbol=ETHUSDC",
                        "side=BUY",
                        "type=LIMIT",
                        "positionSide=LONG",
                        "timeInForce=GTX",
                        "price=90.11",
                        "quantity=0.04",
                        "newClientOrderId=bou-",
                        "signature=",
                    ] {
                        assert!(payload.contains(field), "字段 {field} 缺失");
                    }
                    "400 Bad Request"
                } else {
                    "200 OK"
                };
                write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n\
                    Content-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                    reply.len()
                )
                .unwrap();
            }
        });

        // step.2 运行行情预加载和交易判断，确认明确拒单不会留下冷却记录。
        let config = Config {
            state_file: state_dir.join("test.state"),
            ..Config::load("bou.conf").unwrap()
        };
        let client = RestApi::new(
            ConfigurationRestApi::builder()
                .base_path(base_path)
                .api_key("test-key".to_string())
                .api_secret("test-secret".to_string())
                .retries(0u32)
                .build()
                .unwrap(),
        );
        let trader = Trader::new(config, client.clone()).await.unwrap();
        // 用模拟分钟线填充交易判断所需的收盘价。
        let history = help::help_history(&client, &trader.config.symbol, MINUTE_MS, 1)
            .await
            .unwrap();
        assert_eq!(history, [100.0]);
        let period_sums: Vec<f64> = trader
            .config
            .periods
            .iter()
            .map(|period| history[0] * *period as f64)
            .collect();
        trader
            .judge_trade(&period_sums, Utc::now().timestamp_millis() - 30_000)
            .await
            .unwrap();
        assert!(trader.config.state_file.exists(), "交易判断未发送委托");
        server.join().unwrap();
        assert_eq!(trader.state.lock().await.last_trade, None);
        // 验证程序重启后也不会读到此次拒单的冷却时间。
        assert_eq!(
            help::help_read_last_trade(&trader.config.state_file, &trader.config.symbol).unwrap(),
            None
        );
        std::fs::remove_dir_all(state_dir).unwrap();
    }
}
