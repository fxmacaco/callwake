import importlib, sys, os
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from base import Project
for name in sys.argv[1:]:
    module = importlib.import_module(name)
    for value in list(vars(module).values()):
        if isinstance(value, type) and issubclass(value, Project) and value is not Project: value().write()
