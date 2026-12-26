import tomllib
print(tomllib.load(open("/home/lyz/.lyzbot/config.toml", "rb"))["model"]["api_key"])
