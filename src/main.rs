#![no_std]
#![no_main]

use core::sync::atomic::{AtomicBool, Ordering};

use embassy_executor::Spawner;
use embassy_net::{Runner, StackResources, tcp::TcpSocket};
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::Channel;
use embassy_time::{Duration, Timer};
use embedded_io_async::Write;
use esp_alloc as _;
use esp_backtrace as _;
use esp_hal::{
    clock::CpuClock,
    gpio::{Level, Output, OutputConfig},
    interrupt::software::SoftwareInterruptControl,
    rng::Rng,
    timer::timg::TimerGroup,
};
use esp_println::println;
use esp_radio::wifi::{self, ClientConfig, ModeConfig, WifiController, WifiEvent};

esp_bootloader_esp_idf::esp_app_desc!();

macro_rules! mk_static {
    ($t:ty, $val:expr) => {{
        static STATIC_CELL: static_cell::StaticCell<$t> = static_cell::StaticCell::new();
        STATIC_CELL.uninit().write($val)
    }};
}

const SSID: &str = env!("WIFI_SSID");
const PASSWORD: &str = env!("WIFI_PASSWORD");

const HTTP_PORT: u16 = 80;
const HTTP_HANDLER_COUNT: usize = 4;
const NET_SOCKET_COUNT: usize = 16;
const HEAP_SIZE: usize = 72 * 1024;
const SOCKET_BUF_SIZE: usize = 1024;
const HTTP_READ_BUF_SIZE: usize = 512;
const SOCKET_TIMEOUT_SECS: u64 = 10;
const WIFI_RECONNECT_SECS: u64 = 3;
const TOGGLE_SETTLE_MS: u64 = 10;
const POWER_PULSE_SECS: u64 = 1;
const FORCE_PULSE_SECS: u64 = 15;
const PULSE_GAP_SECS: u64 = 1;
const CMD_QUEUE_SIZE: usize = 4;

const RESP_OK: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: ";
const RESP_CLOSE: &[u8] = b"\r\nConnection: close\r\n\r\n";
const RESP_404: &[u8] = b"HTTP/1.1 404 Not Found\r\nConnection: close\r\nContent-Length: 0\r\n\r\n";

enum LedCommand {
    Toggle,
    Pulse { secs: u64 },
}

static CMD: Channel<CriticalSectionRawMutex, LedCommand, CMD_QUEUE_SIZE> = Channel::new();
static LED_ON: AtomicBool = AtomicBool::new(false);

fn set_led(led: &mut Output<'static>, on: bool) {
    LED_ON.store(on, Ordering::Relaxed);
    if on { led.set_low() } else { led.set_high() }
    println!("LED: {}", if on { "ON" } else { "OFF" });
}

#[embassy_executor::task]
async fn led_task(mut led: Output<'static>) {
    loop {
        match CMD.receive().await {
            LedCommand::Toggle => {
                let new = !LED_ON.load(Ordering::Relaxed);
                set_led(&mut led, new);
            }
            LedCommand::Pulse { secs } => {
                if LED_ON.load(Ordering::Relaxed) {
                    set_led(&mut led, false);
                    Timer::after(Duration::from_secs(PULSE_GAP_SECS)).await;
                }
                set_led(&mut led, true);
                Timer::after(Duration::from_secs(secs)).await;
                set_led(&mut led, false);
            }
        }
    }
}

#[embassy_executor::task]
async fn wifi_connection(mut controller: WifiController<'static>) {
    controller.start_async().await.unwrap();

    loop {
        println!("WiFi: connecting...");
        match controller.connect_async().await {
            Ok(_) => {
                println!("WiFi: connected");
                controller.wait_for_event(WifiEvent::StaDisconnected).await;
                println!("WiFi: disconnected");
            }
            Err(e) => println!("WiFi: error {:?}", e),
        }
        Timer::after(Duration::from_secs(WIFI_RECONNECT_SECS)).await;
    }
}

#[embassy_executor::task]
async fn net_task(mut runner: Runner<'static, wifi::WifiDevice<'static>>) {
    runner.run().await
}

async fn send_response(socket: &mut TcpSocket<'_>, body: &[u8], len: &[u8]) {
    let _ = socket.write_all(RESP_OK).await;
    let _ = socket.write_all(len).await;
    let _ = socket.write_all(RESP_CLOSE).await;
    let _ = socket.write_all(body).await;
}

async fn send_status(socket: &mut TcpSocket<'_>) {
    let on = LED_ON.load(Ordering::Relaxed);
    if on {
        send_response(socket, b"{\"power\":true}", b"14").await;
    } else {
        send_response(socket, b"{\"power\":false}", b"15").await;
    }
}

#[embassy_executor::task(pool_size = 4)]
async fn http_handler(stack: embassy_net::Stack<'static>) {
    stack.wait_config_up().await;

    loop {
        let mut rx_buf = [0u8; SOCKET_BUF_SIZE];
        let mut tx_buf = [0u8; SOCKET_BUF_SIZE];
        let mut socket = TcpSocket::new(stack, &mut rx_buf, &mut tx_buf);
        socket.set_timeout(Some(Duration::from_secs(SOCKET_TIMEOUT_SECS)));

        if let Err(_) = socket.accept(HTTP_PORT).await {
            continue;
        }

        let mut buf = [0u8; HTTP_READ_BUF_SIZE];
        let n = match socket.read(&mut buf).await {
            Ok(0) | Err(_) => { socket.close(); continue }
            Ok(n) => n,
        };

        let req = core::str::from_utf8(&buf[..n]).unwrap_or("");

        if req.starts_with("GET /power") {
            println!("HTTP: GET /power");
            CMD.send(LedCommand::Pulse { secs: POWER_PULSE_SECS }).await;
            send_response(&mut socket, b"{\"action\":\"power\"}", b"18").await;
        } else if req.starts_with("GET /force") {
            println!("HTTP: GET /force");
            CMD.send(LedCommand::Pulse { secs: FORCE_PULSE_SECS }).await;
            send_response(&mut socket, b"{\"action\":\"force\"}", b"18").await;
        } else if req.starts_with("GET /toggle") {
            println!("HTTP: GET /toggle");
            CMD.send(LedCommand::Toggle).await;
            Timer::after(Duration::from_millis(TOGGLE_SETTLE_MS)).await;
            send_status(&mut socket).await;
        } else if req.starts_with("GET /") {
            println!("HTTP: GET /");
            send_status(&mut socket).await;
        } else {
            println!("HTTP: 404");
            let _ = socket.write_all(RESP_404).await;
        }

        let _ = socket.flush().await;
        socket.close();
    }
}

#[esp_rtos::main]
async fn main(spawner: Spawner) {
    esp_println::logger::init_logger_from_env();
    let peripherals = esp_hal::init(
        esp_hal::Config::default().with_cpu_clock(CpuClock::max()),
    );

    esp_alloc::heap_allocator!(size: HEAP_SIZE);

    let timg0 = TimerGroup::new(peripherals.TIMG0);
    let sw_int = SoftwareInterruptControl::new(peripherals.SW_INTERRUPT);
    esp_rtos::start(timg0.timer0, sw_int.software_interrupt0);

    let led = Output::new(peripherals.GPIO8, Level::High, OutputConfig::default());
    spawner.spawn(led_task(led)).ok();

    let radio = mk_static!(esp_radio::Controller<'static>, esp_radio::init().unwrap());
    let (mut controller, interfaces) =
        wifi::new(radio, peripherals.WIFI, Default::default()).unwrap();

    controller
        .set_config(&ModeConfig::Client(
            ClientConfig::default()
                .with_ssid(SSID.try_into().unwrap())
                .with_password(PASSWORD.try_into().unwrap()),
        ))
        .unwrap();

    let seed = { let rng = Rng::new(); (rng.random() as u64) << 32 | rng.random() as u64 };
    let (stack, runner) = embassy_net::new(
        interfaces.sta,
        embassy_net::Config::dhcpv4(Default::default()),
        mk_static!(StackResources<NET_SOCKET_COUNT>, StackResources::<NET_SOCKET_COUNT>::new()),
        seed,
    );

    spawner.spawn(wifi_connection(controller)).ok();
    spawner.spawn(net_task(runner)).ok();
    for _ in 0..HTTP_HANDLER_COUNT {
        spawner.spawn(http_handler(stack)).ok();
    }

    println!("Waiting for IP...");
    stack.wait_config_up().await;
    if let Some(cfg) = stack.config_v4() {
        let ip = cfg.address.address();
        println!("http://{}/power  - 1s pulse", ip);
        println!("http://{}/force  - 15s pulse", ip);
        println!("http://{}/toggle - toggle", ip);
        println!("http://{}/ - status", ip);
    }

    loop { Timer::after(Duration::from_secs(60)).await }
}
