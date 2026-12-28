"""Small text formatting helpers."""


def slugify(text):
    return "-".join(text.lower().split())


def title_case(text):
    return " ".join(word.capitalize() for word in text.split())


def truncate(text, width):
    pass
