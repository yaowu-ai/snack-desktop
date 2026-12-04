(() => {
  const invoke = (command, args) => window.__TAURI_INTERNALS__.invoke(
    'plugin:notification|' + command, args,
  );
  let permission = 'default';

  const syncPermission = () => {
    void invoke('is_permission_granted').then((granted) => {
      if (granted === true) {
        permission = 'granted';
      } else if (granted === false) {
        permission = 'denied';
      } else if (permission === 'default') {
        permission = 'default';
      }
    }).catch((error) => {
      console.warn('[desktop-notification] failed to sync permission:', error);
    });
  };

  function Notification(title, options) {
    void invoke('notify', { options: { ...options, title } }).catch((error) => {
      console.warn('[desktop-notification] native notify failed:', error);
    });
  }

  Object.defineProperty(Notification, 'permission', { get: () => permission });
  Notification.requestPermission = async () => {
    try {
      permission = await invoke('request_permission');
      return permission;
    } catch (error) {
      syncPermission();
      throw error;
    }
  };
  window.Notification = Notification;

  syncPermission();
  window.addEventListener('focus', syncPermission);
})();
