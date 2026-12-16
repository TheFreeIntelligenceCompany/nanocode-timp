from multiprocessing import Manager, Namespace, _Manager as SyncManager

BaseManager = SyncManager
__all__ = ['BaseManager', 'SyncManager', 'Manager', 'Namespace']
