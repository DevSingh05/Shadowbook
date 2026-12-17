"""A strategy that trades every minute so a short Freqtrade session against Shadowbook
exercises entries, exits, leverage and stoploss on exchange. It is a test fixture, not a
strategy for money.

Only the pairs in the config key `probe_strategy_pairs` get signals; ft_flow.py drives the
other whitelisted pairs through Freqtrade's REST API (forceenter / forceexit), so the two
never fight over a pair. Even minutes enter long, odd minutes short, and every strategy
trade is closed by `custom_exit` two minutes after it opened.
"""
from datetime import datetime, timedelta

from pandas import DataFrame

from freqtrade.strategy import IStrategy


class ShadowbookProbe(IStrategy):
    INTERFACE_VERSION = 3
    timeframe = "1m"
    can_short = True
    minimal_roi = {"0": 10}
    stoploss = -0.05
    startup_candle_count = 5
    process_only_new_candles = True

    def _probe_pair(self, pair: str) -> bool:
        return pair in self.config.get("probe_strategy_pairs", [])

    def populate_indicators(self, df: DataFrame, metadata: dict) -> DataFrame:
        return df

    def populate_entry_trend(self, df: DataFrame, metadata: dict) -> DataFrame:
        if not self._probe_pair(metadata["pair"]):
            return df
        minute = df["date"].dt.minute
        df.loc[minute % 2 == 0, "enter_long"] = 1
        df.loc[minute % 2 == 1, "enter_short"] = 1
        return df

    def populate_exit_trend(self, df: DataFrame, metadata: dict) -> DataFrame:
        return df

    def custom_exit(self, pair, trade, current_time: datetime, current_rate, current_profit, **kw):
        if self._probe_pair(pair) and current_time - trade.open_date_utc >= timedelta(minutes=2):
            return "probe_time_exit"
        return None

    def leverage(self, pair, current_time, current_rate, proposed_leverage, max_leverage,
                 entry_tag, side, **kw):
        return 3.0
