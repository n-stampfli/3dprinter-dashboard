// roomsensor: temperature / humidity / air pressure, ESP32-C3 Super Mini + BME280
// module in a small wall box. One firmware for every room; the room name is set
// when compiling (default "printroom"):
//   printroom  next to the printer and filament (read by the 3D printer dashboard)
//   bedroom    any other room
// Build:  arduino-cli compile --fqbn esp32:esp32:esp32c3:CDCOnBoot=cdc
//           --build-property "compiler.cpp.extra_flags=-DROOM=\"bedroom\"" firmware/roomsensor
// The name becomes the Wi-Fi hostname, the OTA name and "name" in /status.
//
// Port 80:  /        short text info
//           /status  JSON: last reading + Wi-Fi + uptime (the dashboard reads this every minute)
// Over-the-air updates with ArduinoOTA (password in secrets.h).
//
// Wiring (BME280 module -> Super Mini), with example wire colours:
//   VIN  <- 3V3   (yellow)  NOT 5V: see below
//   GND  <- GND   (black)
//   SCL  <- GPIO 7 (green)
//   SDA  <- GPIO 6 (orange)
// The module is the "5 V version with level shifter". Its level shifter pulls SDA/SCL
// up to whatever VIN gets. On 5V that would put 5 V on the ESP32-C3 pins, which are
// 3.3 V only. On 3V3 the module's regulator still gives the BME280 enough (it runs
// from 1.7 V), and the lines stay at 3.3 V.
// GPIO 6/7 because 8 (blue LED) and 9 (BOOT button) are strapping pins.
//
// The sensor measures once every READ_EVERY_MS in "forced" mode and sleeps in between,
// so it does not warm itself up. The ESP32 board does warm up a little: keep the
// sensor away from the board in the box (the dashboard has ROOM_TEMP_OFFSET to correct it).
// Values are raw (no offset applied here).

#include <WiFi.h>
#include <ESPmDNS.h>
#include <ArduinoOTA.h>
#include <WebServer.h>
#include <Wire.h>
#include <Adafruit_BME280.h>
#include "secrets.h"  // WIFI_SSID, WIFI_PASSWORD, OTA_PASSWORD (not in git)

#ifndef ROOM
#define ROOM "printroom"
#endif
#define HOSTNAME ROOM
#define SDA_PIN 6
#define SCL_PIN 7
// GPIO 8 (blue LED) is never touched: it sits next to SCL (7), and a solder bridge
// 7-8 made the LED pin fight the I2C clock on one board.
#define READ_EVERY_MS 30000

Adafruit_BME280 bme;
WebServer server(80);

bool sensorOk = false;
uint8_t sensorAddr = 0;
uint8_t chipId = 0;
String sensorError = "not started";
float tempC = NAN, humidity = NAN, pressureHpa = NAN;
unsigned long readAt = 0;      // millis() of the last good reading (0 = none yet)
unsigned long readsOk = 0, readsFailed = 0;
unsigned long wifiLostAt = 0;
bool lowTxPower = false;

// Reads the chip id register directly, so a BMP280 (no humidity) gets a clear message.
// Up to 25 tries, 10 ms apart: on one board the first ~5 I2C
// transfers after a few seconds of quiet always fail (error 4), then all work.
// This also wakes the bus before every measurement (see readSensor).
static int readChipId(uint8_t addr) {
  int e = 0, n = 0;
  for (int attempt = 0; attempt < 25; attempt++) {
    Wire.beginTransmission(addr);
    Wire.write(0xD0);
    e = Wire.endTransmission();
    n = e == 0 ? Wire.requestFrom(addr, (uint8_t)1) : -1;
    if (n == 1) return Wire.read();
    delay(10);
  }
  Serial.printf("i2c 0x%02X: no answer after 25 tries (end=%d got=%d)\n", addr, e, n);
  return -1;
}

static bool initSensor() {
  sensorOk = false;
  for (uint8_t addr : {0x76, 0x77}) {
    int id = readChipId(addr);
    if (id < 0) continue;
    sensorAddr = addr;
    chipId = id;
    if (id == 0x58) {
      sensorError = "found a BMP280 (no humidity), not a BME280";
      return false;
    }
    if (id != 0x60) {
      sensorError = "unknown chip id 0x" + String(id, HEX) + " at 0x" + String(addr, HEX);
      return false;
    }
    bool started = false;
    for (int attempt = 0; attempt < 3 && !started; attempt++) {
      started = bme.begin(addr, &Wire);
      if (!started) delay(20);
    }
    if (!started) {
      sensorError = "BME280 found but did not start";
      return false;
    }
    bme.setSampling(Adafruit_BME280::MODE_FORCED,
                    Adafruit_BME280::SAMPLING_X1,  // temperature
                    Adafruit_BME280::SAMPLING_X1,  // pressure
                    Adafruit_BME280::SAMPLING_X1,  // humidity
                    Adafruit_BME280::FILTER_OFF);
    sensorOk = true;
    sensorError = "";
    return true;
  }
  sensorAddr = 0;
  sensorError = "no sensor on I2C (0x76 / 0x77): check the 4 wires";
  return false;
}

static int ctrlHum = -1;     // last read-back of register 0xF2 (should be 1 = humidity x1)
static int humRaw = -1;      // last raw humidity register 0xFD/0xFE (0x8000 = humidity skipped)

static bool writeReg(uint8_t reg, uint8_t val) {
  for (int attempt = 0; attempt < 5; attempt++) {
    Wire.beginTransmission(sensorAddr);
    Wire.write(reg);
    Wire.write(val);
    if (Wire.endTransmission() == 0) return true;
    delay(5);
  }
  return false;
}

static int readRegs(uint8_t reg, uint8_t n) {   // up to 2 bytes, big-endian
  for (int attempt = 0; attempt < 5; attempt++) {
    Wire.beginTransmission(sensorAddr);
    Wire.write(reg);
    if (Wire.endTransmission() == 0 && Wire.requestFrom(sensorAddr, n) == n) {
      int v = 0;
      for (int i = 0; i < n; i++) v = (v << 8) | Wire.read();
      return v;
    }
    delay(5);
  }
  return -1;
}

// ctrl_hum = x1, then ctrl_meas = temp x1, pressure x1, forced mode (0x25):
// a ctrl_hum change only takes effect after the ctrl_meas write. Waits until done.
static bool startForced() {
  if (!writeReg(0xF2, 0x01)) return false;
  ctrlHum = readRegs(0xF2, 1);
  if (ctrlHum < 0 || (ctrlHum & 0x07) != 0x01) return false;
  if (!writeReg(0xF4, 0x25)) return false;
  for (int i = 0; i < 50; i++) {             // a x1/x1/x1 measurement takes about 10 ms
    delay(5);
    int st = readRegs(0xF3, 1);
    if (st >= 0 && !(st & 0x08)) {
      humRaw = readRegs(0xFD, 2);
      return humRaw >= 0;
    }
  }
  return false;
}

static void readSensor() {
  if (!sensorOk && !initSensor()) {
    readsFailed++;
    return;
  }
  float t = NAN, h = NAN, p = NAN;
  bool good = false;
  // Two tries: one bad transfer in the middle of a measurement gives garbage values.
  for (int attempt = 0; attempt < 2 && !good; attempt++) {
    if (readChipId(sensorAddr) != chipId) {   // wakes the bus (see readChipId)
      sensorError = "sensor stopped answering";
      continue;
    }
    // Humidity froze at its first value on both boards (2026-11-28: 3 days at 61.9 %
    // while the temperature moved 4 C): the humidity setting (ctrl_hum) can be lost
    // in a failed transfer, and then the chip skips humidity and repeats its old
    // value. So write the settings before EVERY measurement and read them back.
    if (!startForced()) {
      sensorError = "could not set up the measurement (ctrl_hum " + String(ctrlHum) + ")";
      continue;
    }
    t = bme.readTemperature(); h = bme.readHumidity(); p = bme.readPressure();
    // Plausible for a room or cellar; anything else means a bad transfer, a loose wire or a dead sensor.
    good = !(isnan(t) || isnan(h) || isnan(p) || t < -20 || t > 60 || h < 0 || h > 100 || p < 70000 || p > 110000);
    if (!good) sensorError = "implausible reading t=" + String(t, 2) + " h=" + String(h, 1) + " p=" + String(p, 0);
  }
  if (!good) {
    sensorOk = false;
    readsFailed++;
    return;
  }
  sensorError = "";
  tempC = t;
  humidity = h;
  pressureHpa = p / 100.0;
  readAt = millis();
  readsOk++;
}

static String num(float v, int digits) {
  return isnan(v) ? String("null") : String(v, digits);
}

static void handleStatus() {
  bool fresh = readAt && millis() - readAt < 3UL * READ_EVERY_MS;
  String j = "{";
  j += "\"name\":\"" HOSTNAME "\",";
  j += "\"sensor\":\"" + String(chipId == 0x58 ? "BMP280" : "BME280") + "\",";
  j += "\"ok\":" + String(sensorOk && fresh ? "true" : "false") + ",";
  j += "\"error\":\"" + sensorError + "\",";
  j += "\"temp_c\":" + (fresh ? num(tempC, 2) : String("null")) + ",";
  j += "\"humidity\":" + (fresh ? num(humidity, 1) : String("null")) + ",";
  j += "\"pressure_hpa\":" + (fresh ? num(pressureHpa, 1) : String("null")) + ",";
  j += "\"age_s\":" + (readAt ? String((millis() - readAt) / 1000) : String("null")) + ",";
  j += "\"every_s\":" + String(READ_EVERY_MS / 1000) + ",";
  j += "\"ctrl_hum\":" + String(ctrlHum) + ",";
  j += "\"hum_raw\":" + String(humRaw) + ",";
  j += "\"reads_ok\":" + String(readsOk) + ",";
  j += "\"reads_failed\":" + String(readsFailed) + ",";
  j += "\"ip\":\"" + WiFi.localIP().toString() + "\",";
  j += "\"rssi\":" + String(WiFi.RSSI()) + ",";
  j += "\"low_tx_power\":" + String(lowTxPower ? "true" : "false") + ",";
  j += "\"uptime_s\":" + String(millis() / 1000);
  j += "}";
  server.sendHeader("Cache-Control", "no-store");
  server.send(200, "application/json", j);
}

static void handleRoot() {
  String s = "printroom (ESP32-C3 + BME280)\n";
  s += "temperature: " + num(tempC, 1) + " C\n";
  s += "humidity:    " + num(humidity, 0) + " %\n";
  s += "pressure:    " + num(pressureHpa, 0) + " hPa\n";
  if (sensorError.length()) s += "sensor:      " + sensorError + "\n";
  s += "JSON: http://" + WiFi.localIP().toString() + "/status\n";
  server.send(200, "text/plain", s);
}

static bool connectWifi(int seconds) {
  WiFi.begin(WIFI_SSID, WIFI_PASSWORD);
  for (int i = 0; i < seconds * 2 && WiFi.status() != WL_CONNECTED; i++) {
    delay(500);
    Serial.print(".");
  }
  return WiFi.status() == WL_CONNECTED;
}

void setup() {
  Serial.begin(115200);
  delay(300);
  Serial.printf("\n%s starting\n", HOSTNAME);

  Wire.begin(SDA_PIN, SCL_PIN, 100000);
  delay(50);
  if (initSensor()) Serial.printf("SENSOR OK BME280 at 0x%02X\n", sensorAddr);
  else Serial.printf("SENSOR PROBLEM: %s\n", sensorError.c_str());

  WiFi.mode(WIFI_STA);
  WiFi.setHostname(HOSTNAME);
  WiFi.setAutoReconnect(true);
  Serial.print("WiFi");
  if (!connectWifi(20)) {
    // Many ESP32-C3 Super Minis cannot connect at full transmit power (a known
    // antenna/layout problem of these boards); 8.5 dBm usually works.
    Serial.print(" retry with low transmit power");
    WiFi.disconnect();
    WiFi.setTxPower(WIFI_POWER_8_5dBm);
    lowTxPower = true;
    if (!connectWifi(20)) {
      Serial.println("\nWIFI FAILED, restarting");
      ESP.restart();
    }
  }
  Serial.printf("\nWIFI OK ip=%s rssi=%d low_tx=%d\n", WiFi.localIP().toString().c_str(), WiFi.RSSI(), lowTxPower);

  MDNS.begin(HOSTNAME);
  ArduinoOTA.setHostname(HOSTNAME);
  ArduinoOTA.setPassword(OTA_PASSWORD);
  ArduinoOTA.begin();
  server.on("/", handleRoot);
  server.on("/status", handleStatus);
  server.onNotFound([]() { server.send(404, "text/plain", "not found"); });
  server.begin();
  readSensor();
  Serial.printf("READY http://%s/status\n", WiFi.localIP().toString().c_str());
}

void loop() {
  ArduinoOTA.handle();
  server.handleClient();
  static unsigned long lastRead = 0;
  if (millis() - lastRead >= READ_EVERY_MS) {
    lastRead = millis();
    readSensor();
    Serial.printf("read t=%s h=%s p=%s %s\n", num(tempC, 2).c_str(), num(humidity, 1).c_str(),
                  num(pressureHpa, 1).c_str(), sensorError.c_str());
  }
  // If Wi-Fi stays lost for 2 minutes, restart (auto-reconnect sometimes sticks).
  if (WiFi.status() != WL_CONNECTED) {
    if (!wifiLostAt) wifiLostAt = millis();
    else if (millis() - wifiLostAt > 120000) ESP.restart();
  } else {
    wifiLostAt = 0;
  }
  delay(5);
}
