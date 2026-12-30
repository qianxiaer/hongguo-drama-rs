#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

fn main() {
    // 必须在初始化单实例锁和打开 SQLite 之前在主线程同步等待旧进程退出，防止便携更新重启被单实例误杀。
    hongguo_drama_rs_lib::updater::wait_for_parent_pid_if_requested();
    hongguo_drama_rs_lib::run()
}
