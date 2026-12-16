from multiprocessing import Process, active_children, current_process, parent_process

BaseProcess = Process
__all__ = ['BaseProcess', 'Process', 'current_process', 'parent_process', 'active_children']
