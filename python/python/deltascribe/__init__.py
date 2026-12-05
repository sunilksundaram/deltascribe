"""deltascribe: Format-aware, bit-exact lossless document delta & Git-like versioning."""

from deltascribe._native import Repository, diff_documents

__all__ = ["Repository", "diff_documents"]
__version__ = "0.1.0"
