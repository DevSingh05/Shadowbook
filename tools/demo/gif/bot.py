from eth_account import Account
from hyperliquid.exchange import Exchange
print(Exchange(Account.create(), "http://localhost:3001").market_open("BTC", True, 0.001))
