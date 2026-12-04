(() => {
  const invoke = (command, args) => window.__TAURI_INTERNALS__.invoke(
    'plugin:notification|' + command, args,
  );
  let permission = 'default';
  function Notification(title, options) {
    void invoke('notify', { options: { ...options, title } }).catch(() => {});
  }
  Object.defineProperty(Notification, 'permission', { get: () => permission });
  Notification.requestPermission = async () => {
    permission = await invoke('request_permission');
    return permission;
  };
  window.Notification = Notification;
  void invoke('is_permission_granted').then((granted) => {
    if (permission === 'default' && granted !== null) {
      permission = granted ? 'granted' : 'denied';
    }
  }).catch(() => {});
})();
