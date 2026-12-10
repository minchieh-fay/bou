use crate::help;
use std::path::{Path, PathBuf};

/// 保存实盘连接参数和均线策略配置。
#[derive(Clone)]
pub struct Config {
    pub keyfile: PathBuf,
    pub symbol: String,
    pub quantity: f64,
    pub base_fangda: f64,
    pub periods: Vec<usize>,
    pub rate: f64,
    pub longest_ma_rate_enabled: bool,
    pub max_buy_add_price: f64,
    pub min_sell_add_price: f64,
    pub cooldown_minutes: usize,
    pub state_file: PathBuf,
}

impl Config {
    /// 读取与回测配置同格式的实盘参数并校验取值。
    pub fn load(path: &str) -> Result<Self, String> {
        // step.1 设置可直接用于实盘的默认值，并使用文件参数覆盖。
        let mut config = Self {
            keyfile: "/root/key".into(),
            symbol: "ETHUSDC".into(),
            quantity: 0.02,
            base_fangda: 2.0,
            periods: vec![1, 2, 3, 4, 10, 30, 60, 240, 480, 1500],
            rate: 0.01,
            longest_ma_rate_enabled: false,
            max_buy_add_price: 3500.0,
            min_sell_add_price: 1500.0,
            cooldown_minutes: 1440,
            state_file: "data/bou.state".into(),
        };
        // 读取实盘连接配置和策略参数。
        for (key, value) in help::help_read_config(path)? {
            // 识别配置字段并将文本转换为策略使用的数据类型。
            help::help_apply_config(&mut config, &key, &value)
                .map_err(|error| format!("配置项 {key} 无效: {error}"))?;
        }

        // step.2 校验策略参数并将运行文件定位到配置目录。
        if config.periods.is_empty()
            || config
                .periods
                .iter()
                .any(|&period| period == 0 || period > 1_000_000)
            || !config.quantity.is_finite()
            || config.quantity <= 0.0
            || [
                config.rate,
                config.base_fangda,
                config.max_buy_add_price,
                config.min_sell_add_price,
            ]
            .iter()
            .any(|value| !value.is_finite() || *value < 0.0)
            || config.cooldown_minutes > i64::MAX as usize / 60_000
            || config.base_fangda < 1.0
            || config.symbol.is_empty()
            || !config
                .symbol
                .bytes()
                .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit())
        {
            return Err("配置参数超出允许范围".into());
        }
        config.periods.sort_unstable();
        config.periods.dedup();
        let directory = Path::new(path).parent().unwrap_or(Path::new("."));
        config.keyfile = directory.join(config.keyfile);
        config.state_file = directory.join(config.state_file);
        Ok(config)
    }
}
