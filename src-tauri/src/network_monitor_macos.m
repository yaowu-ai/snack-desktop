#import <Foundation/Foundation.h>
#import <Network/Network.h>

typedef void (*SnackNetworkStatusCallback)(uint8_t status, void *context);
typedef void (*SnackNetworkReleaseCallback)(void *context);

// 0 = unknown, 1 = online (satisfied/satisfiable), 2 = offline (unsatisfied/invalid)
static uint8_t snack_map_path_status(nw_path_status_t status) {
    switch (status) {
        case nw_path_status_satisfied:
        case nw_path_status_satisfiable:
            return 1;
        case nw_path_status_unsatisfied:
        case nw_path_status_invalid:
        default:
            return 2;
    }
}

void *snack_network_monitor_start(
    SnackNetworkStatusCallback callback,
    SnackNetworkReleaseCallback release_callback,
    void *context
) {
    if (!callback) {
        if (release_callback && context) {
            release_callback(context);
        }
        return NULL;
    }
    nw_path_monitor_t monitor = nw_path_monitor_create();
    if (!monitor) {
        if (release_callback && context) {
            release_callback(context);
        }
        return NULL;
    }
    dispatch_queue_t queue =
        dispatch_queue_create("cn.yaowutech.snack.network-monitor", DISPATCH_QUEUE_SERIAL);
    nw_path_monitor_set_update_handler(monitor, ^(nw_path_t path) {
        uint8_t mapped = snack_map_path_status(nw_path_get_status(path));
        callback(mapped, context);
    });
    nw_path_monitor_set_cancel_handler(monitor, ^{
        if (release_callback && context) {
            release_callback(context);
        }
    });
    nw_path_monitor_set_queue(monitor, queue);
    nw_path_monitor_start(monitor);
    return (__bridge_retained void *)monitor;
}

void snack_network_monitor_stop(void *handle) {
    if (!handle) {
        return;
    }
    nw_path_monitor_t monitor = (__bridge_transfer nw_path_monitor_t)handle;
    nw_path_monitor_cancel(monitor);
}
