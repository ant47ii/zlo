use core::convert::Infallible;
use core::fmt;

use embedded_nrf24l01_async::{Configuration, Device};
use serde::{Deserialize, Serialize};

use embedded_hal::digital::OutputPin;
use embedded_hal_async::spi::SpiDevice;

use embassy_time::{Duration, Instant, Timer};

use crate::{NrfRx, NrfTx};

/// Максимальный payload nRF24L01+ / Si24R1
pub const MAX_PAYLOAD: usize = 32;

/// Таймаут ожидания завершения передачи.
///
/// Худший случай при ARD=1 (500 мкс), ARC=5, 2 Mbps и payload ~3 байта —
/// около 3.8 мс, поэтому 5 мс дают запас. При смене скорости, ARC или
/// размера пакета значение нужно пересчитать:
/// `ARC * ARD + (ARC + 1) * (пакет + ACK)`.
pub const SEND_TIMEOUT: Duration = Duration::from_millis(5);

/// Пауза между опросами статуса TX.
/// Радио меняет состояние с шагом ARD=500 мкс, чаще опрашивать смысла нет.
const SEND_POLL_INTERVAL: Duration = Duration::from_micros(250);

/// Ошибка отправки пакета.
///
/// `defmt` в крейте нет: для логов и дисплея используй [`SendError::as_str`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendError {
	/// TX FIFO полон, пакет не поставлен в очередь
	Busy,
	/// Пакет не поместился в предоставленный буфер
	Serialize,
	/// Исчерпаны авто-ретрансмиссии, ACK не получен (`MAX_RT`)
	NoAck,
	/// Передача не завершилась за [`SEND_TIMEOUT`]
	Timeout,
	/// Ошибка обмена по SPI
	Spi,
}

impl SendError {
	/// Короткое описание для OLED и логов
	pub const fn as_str(self) -> &'static str {
		match self {
			Self::Busy => "BUSY",
			Self::Serialize => "SIZE",
			Self::NoAck => "NOACK",
			Self::Timeout => "TIMEOUT",
			Self::Spi => "SPI",
		}
	}
}

impl fmt::Display for SendError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(self.as_str())
	}
}

/// Ошибка приёма пакета.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadError {
	/// Ошибка опроса статуса радиочипа
	Status,
	/// Ошибка чтения payload из FIFO
	Fifo,
	/// Пакет не разобрался `postcard`: битые данные или другая версия прошивки
	Parse,
}

impl ReadError {
	/// Короткое описание для OLED и логов
	pub const fn as_str(self) -> &'static str {
		match self {
			Self::Status => "STATUS",
			Self::Fifo => "FIFO",
			Self::Parse => "PARSE",
		}
	}
}

impl fmt::Display for ReadError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(self.as_str())
	}
}

/// Аварийное завершение передачи: снять CE, затем очистить FIFO и прерывания.
/// Порядок важен: пока CE высок, радио продолжает передавать.
/// Ошибки SPI здесь намеренно игнорируются — это уже путь восстановления.
async fn abort_send<CE, SPI>(tx: &mut NrfTx<CE, SPI>)
where
	CE: OutputPin<Error = Infallible>,
	SPI: SpiDevice,
{
	tx.device().ce_disable();
	let _ = tx.flush_tx().await;
	let _ = tx.clear_interrupts().await;
}

/// Джойстик
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
pub struct JoystickCoords {
	pub x: i8,
	pub y: i8,
}

/// Команды
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
pub enum JoystickCommand {

}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
pub enum RadioPackage {
	Coords(JoystickCoords),
	Command(JoystickCommand)
	// TODO: добавить рукопожатие?
}

/// Отправить пакет
///
/// `Ok(())` — пакет доставлен и получен ACK.
/// Остальные исходы различимы через [`SendError`].
pub async fn send<CE, SPI>(
	tx: &mut NrfTx<CE, SPI>, 
	radio_package: RadioPackage, 
	buffer: &mut [u8]
) -> Result<(), SendError>
where
	CE: OutputPin<Error = Infallible>,
	SPI: SpiDevice
{
	if !tx.can_send().await.map_err(|_| SendError::Spi)? {
		return Err(SendError::Busy);
	}

	buffer.fill(0);
	let packet = postcard::to_slice(&radio_package, buffer).map_err(|_| SendError::Serialize)?;
	if tx.send(packet).await.is_err() {
		return Err(SendError::Spi);
	}

	// Дедлайн проверяется между завершёнными SPI-транзакциями, а не через
	// with_timeout: отмена future внутри SpiDevice::transaction оставляет
	// CS низким (в embedded-hal-bus нет Drop-guard) и рвёт посылку.
	let deadline = Instant::now() + SEND_TIMEOUT;

	loop {
		match tx.poll_send().await {
			// ACK получен, драйвер уже сбросил прерывания и снял CE.
			Ok(true) => return Ok(()),
			// Исчерпаны ретрансмиссии: драйвер уже сделал flush_tx,
			// clear_interrupts и ce_disable.
			Ok(false) => return Err(SendError::NoAck),
			// Ошибка SPI — это не «ещё передаётся», не ждём таймаут.
			Err(nb::Error::Other(_)) => {
				abort_send(tx).await;
				return Err(SendError::Spi);
			}
			Err(nb::Error::WouldBlock) => {}
		}

		if Instant::now() >= deadline {
			abort_send(tx).await;
			return Err(SendError::Timeout);
		}

		Timer::after(SEND_POLL_INTERVAL).await;
	}
}

/// Прочитать эфир
///
/// `Ok(None)` — данных нет, `Ok(Some(_))` — принят пакет.
pub async fn read<CE, SPI>(
	rx: &mut NrfRx<CE, SPI>
) -> Result<Option<RadioPackage>, ReadError> 
where
	CE: OutputPin,
	SPI: SpiDevice 
{
	match rx.can_read().await {
		Ok(Some(_)) => {			
			let payload = rx.read().await.map_err(|_| ReadError::Fifo)?;
			postcard::from_bytes::<RadioPackage>(&payload)
				.map(Some)
				.map_err(|_| ReadError::Parse)
		}
		Ok(None) => { Ok(None) }
		Err(_) => { Err(ReadError::Status) }
	}
}

pub async fn clear_interrupts<CE, SPI>(rx: &mut NrfRx<CE, SPI>) 
where
	CE: OutputPin,
	SPI: SpiDevice 
{
	let _ = rx.clear_interrupts().await;
}
