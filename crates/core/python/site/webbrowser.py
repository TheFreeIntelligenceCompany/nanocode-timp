class Error(Exception):
    pass


class BaseBrowser:
    def __init__(self, name=''):
        self.name = name
        self.basename = name

    def open(self, url, new=0, autoraise=True):
        return False

    def open_new(self, url):
        return self.open(url, 1)

    def open_new_tab(self, url):
        return self.open(url, 2)


class GenericBrowser(BaseBrowser):
    def __init__(self, name):
        if isinstance(name, str):
            self.name = name
            self.args = ['%s']
        else:
            self.name = name[0]
            self.args = name[1:]
        self.basename = self.name


class BackgroundBrowser(GenericBrowser):
    pass


class UnixBrowser(BaseBrowser):
    pass


_default = BaseBrowser()
_browsers = {}


def register(name, klass, instance=None, *, preferred=False):
    _browsers[name.lower()] = (klass, instance)


def get(using=None):
    if using is None:
        return _default
    entry = _browsers.get(using.lower())
    if entry is None:
        return _default
    klass, instance = entry
    if instance is not None:
        return instance
    return klass() if klass is not None else _default


def open(url, new=0, autoraise=True):
    return False


def open_new(url):
    return False


def open_new_tab(url):
    return False


__all__ = [
    'Error',
    'BaseBrowser',
    'GenericBrowser',
    'BackgroundBrowser',
    'UnixBrowser',
    'open',
    'open_new',
    'open_new_tab',
    'get',
    'register',
]
