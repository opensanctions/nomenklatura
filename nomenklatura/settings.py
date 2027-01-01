from pathlib import Path

from rigour.env import env_int, env_opt, env_str

TESTING = False

DB_PATH = Path("nomenklatura.db").resolve()
DEFAULT_DB_URL = f"sqlite:///{DB_PATH.as_posix()}"
DB_URL = env_str("NOMENKLATURA_DB_URL", "")
if DB_URL is None or not len(DB_URL):
    DB_URL = DEFAULT_DB_URL
DB_POOL_SIZE = env_int("NOMENKLATURA_DB_POOL_SIZE", 5)
DB_STMT_TIMEOUT = env_int("NOMENKLATURA_DB_STMT_TIMEOUT", 10000)

STATEMENT_TABLE = env_str("NOMENKLATURA_STATEMENT_TABLE", "statement")
STATEMENT_BATCH = env_int("NOMENKLATURA_STATEMENT_BATCH", 1500)

DUCKDB_MEMORY = env_opt("NOMENKLATURA_DUCKDB_MEMORY")
DUCKDB_THREADS = env_opt("NOMENKLATURA_DUCKDB_THREADS")

# Page cache sizes of the redb files, in megabytes. A cache size is not a
# memory limit: the process grows by more than the cache does.
STORE_CACHE = env_int("NOMENKLATURA_STORE_CACHE", 16)
BLOCKER_CACHE = env_int("NOMENKLATURA_BLOCKER_CACHE", 64)

LEVELDB_MAX_FILES = env_int("NOMENKLATURA_LEVELDB_MAX_FILES", 500)
LEVELDB_BUFFER = env_int("NOMENKLATURA_LEVELDB_BUFFER", 20)
