// printercam: ESP32-CAM (AI Thinker) above the A1 mini plate, with the 12-LED
// light ring on the same board.
//
// Port 80:  /            short text info
//           /capture     one JPEG picture
//           /status      JSON (wifi, uptime, light, picture size)
//           /light       ?on=0|1  &level=0-100 (percent of the safe maximum)
//           /set         ?size=svga|xga|sxga|uxga  &quality=8-30
// Port 81:  /stream      MJPEG stream (keep to 1 viewer: the dashboard proxies it)
// Over-the-air updates with ArduinoOTA (password in secrets.h).
//
// Wiring of the ring: DIN <- 330 ohm <- GPIO 13, 5V <- board 5V, GND <- board GND.
// GPIO 4 is the bright built-in flash LED: kept off. No SD card (its pins are reused).

#include <WiFi.h>
#include <ESPmDNS.h>
#include <ArduinoOTA.h>
#include <Adafruit_NeoPixel.h>
#include "esp_camera.h"
#include "esp_http_server.h"
#include "secrets.h"  // WIFI_SSID, WIFI_PASSWORD, OTA_PASSWORD (not in git)

#define HOSTNAME "printercam"

// Light ring
#define RING_PIN 13
#define RING_LEDS 12
// Hard cap: 64 of 255 per colour = about 25 % white, roughly 0.2 A for the ring.
// Full white would be about 0.7 A, too much for USB together with the camera.
#define RING_MAX 64
#define FLASH_LED_PIN 4

// AI Thinker camera pins
#define PWDN_GPIO_NUM 32
#define RESET_GPIO_NUM -1
#define XCLK_GPIO_NUM 0
#define SIOD_GPIO_NUM 26
#define SIOC_GPIO_NUM 27
#define Y9_GPIO_NUM 35
#define Y8_GPIO_NUM 34
#define Y7_GPIO_NUM 39
#define Y6_GPIO_NUM 36
#define Y5_GPIO_NUM 21
#define Y4_GPIO_NUM 19
#define Y3_GPIO_NUM 18
#define Y2_GPIO_NUM 5
#define VSYNC_GPIO_NUM 25
#define HREF_GPIO_NUM 23
#define PCLK_GPIO_NUM 22

Adafruit_NeoPixel ring(RING_LEDS, RING_PIN, NEO_GRB + NEO_KHZ800);
bool lightOn = false;
int lightLevel = 100;  // percent of RING_MAX
httpd_handle_t webHttpd = NULL;
httpd_handle_t streamHttpd = NULL;
volatile int streamClients = 0;
unsigned long wifiLostAt = 0;

static void applyLight() {
  uint8_t v = lightOn ? (uint8_t)((RING_MAX * lightLevel) / 100) : 0;
  for (int i = 0; i < RING_LEDS; i++) ring.setPixelColor(i, ring.Color(v, v, v));
  ring.show();
}

static bool initCamera() {
  camera_config_t c = {};
  c.ledc_channel = LEDC_CHANNEL_0;
  c.ledc_timer = LEDC_TIMER_0;
  c.pin_d0 = Y2_GPIO_NUM; c.pin_d1 = Y3_GPIO_NUM; c.pin_d2 = Y4_GPIO_NUM; c.pin_d3 = Y5_GPIO_NUM;
  c.pin_d4 = Y6_GPIO_NUM; c.pin_d5 = Y7_GPIO_NUM; c.pin_d6 = Y8_GPIO_NUM; c.pin_d7 = Y9_GPIO_NUM;
  c.pin_xclk = XCLK_GPIO_NUM; c.pin_pclk = PCLK_GPIO_NUM; c.pin_vsync = VSYNC_GPIO_NUM;
  c.pin_href = HREF_GPIO_NUM; c.pin_sccb_sda = SIOD_GPIO_NUM; c.pin_sccb_scl = SIOC_GPIO_NUM;
  c.pin_pwdn = PWDN_GPIO_NUM; c.pin_reset = RESET_GPIO_NUM;
  c.xclk_freq_hz = 10000000;  // 10 MHz: less radio interference on ESP32-CAM boards than 20 MHz
  c.pixel_format = PIXFORMAT_JPEG;
  if (psramFound()) {
    c.frame_size = FRAMESIZE_UXGA;  // allocate for the biggest size, then drop to SVGA
    c.jpeg_quality = 12;
    c.fb_count = 2;
    c.fb_location = CAMERA_FB_IN_PSRAM;
    // WHEN_EMPTY: the sensor stops filling buffers when nobody takes frames.
    // GRAB_LATEST captured nonstop and starved Wi-Fi (heavy packet loss).
    c.grab_mode = CAMERA_GRAB_WHEN_EMPTY;
  } else {
    c.frame_size = FRAMESIZE_SVGA;
    c.jpeg_quality = 14;
    c.fb_count = 1;
    c.fb_location = CAMERA_FB_IN_DRAM;
    c.grab_mode = CAMERA_GRAB_WHEN_EMPTY;
  }
  esp_err_t err = esp_camera_init(&c);
  if (err != ESP_OK) {
    Serial.printf("CAMERA INIT FAILED 0x%x\n", err);
    return false;
  }
  sensor_t *s = esp_camera_sensor_get();
  Serial.printf("camera sensor PID 0x%x\n", s->id.PID);
  if (s->id.PID == OV3660_PID) {  // some modules sold as OV2640 are an OV3660
    s->set_vflip(s, 1);           // OV3660 comes out upside down
    s->set_brightness(s, 1);
    s->set_saturation(s, -2);
  }
  s->set_framesize(s, FRAMESIZE_SVGA);  // 800x600 to start; /set?size= changes it
  return true;
}

static String arg(httpd_req_t *req, const char *key) {
  char q[128], v[32];
  if (httpd_req_get_url_query_str(req, q, sizeof(q)) != ESP_OK) return "";
  if (httpd_query_key_value(q, key, v, sizeof(v)) != ESP_OK) return "";
  return String(v);
}

static esp_err_t sendJson(httpd_req_t *req, const String &body) {
  httpd_resp_set_type(req, "application/json");
  httpd_resp_set_hdr(req, "Cache-Control", "no-store");
  return httpd_resp_send(req, body.c_str(), body.length());
}

static const char *sizeName(framesize_t f) {
  switch (f) {
    case FRAMESIZE_SVGA: return "svga";
    case FRAMESIZE_XGA: return "xga";
    case FRAMESIZE_SXGA: return "sxga";
    case FRAMESIZE_UXGA: return "uxga";
    default: return "other";
  }
}

static String statusJson() {
  sensor_t *s = esp_camera_sensor_get();
  String j = "{";
  j += "\"name\":\"" HOSTNAME "\",";
  j += "\"ip\":\"" + WiFi.localIP().toString() + "\",";
  j += "\"rssi\":" + String(WiFi.RSSI()) + ",";
  j += "\"uptime_s\":" + String(millis() / 1000) + ",";
  j += "\"light\":" + String(lightOn ? "true" : "false") + ",";
  j += "\"level\":" + String(lightLevel) + ",";
  j += "\"size\":\"" + String(s ? sizeName((framesize_t)s->status.framesize) : "none") + "\",";
  j += "\"quality\":" + String(s ? s->status.quality : 0) + ",";
  j += "\"stream_clients\":" + String(streamClients) + ",";
  j += "\"psram\":" + String(psramFound() ? "true" : "false") + ",";
  j += "\"free_heap\":" + String(ESP.getFreeHeap());
  j += "}";
  return j;
}

static esp_err_t rootHandler(httpd_req_t *req) {
  String t = "printercam\n/capture  /status  /light?on=1&level=100  /set?size=xga&quality=12\n"
             "stream: http://" + WiFi.localIP().toString() + ":81/stream\n";
  httpd_resp_set_type(req, "text/plain");
  return httpd_resp_send(req, t.c_str(), t.length());
}

static esp_err_t statusHandler(httpd_req_t *req) { return sendJson(req, statusJson()); }

static esp_err_t captureHandler(httpd_req_t *req) {
  camera_fb_t *fb = esp_camera_fb_get();
  if (!fb) {
    httpd_resp_send_500(req);
    return ESP_FAIL;
  }
  httpd_resp_set_type(req, "image/jpeg");
  httpd_resp_set_hdr(req, "Cache-Control", "no-store");
  esp_err_t r = httpd_resp_send(req, (const char *)fb->buf, fb->len);
  esp_camera_fb_return(fb);
  return r;
}

static esp_err_t lightHandler(httpd_req_t *req) {
  String on = arg(req, "on"), lv = arg(req, "level");
  if (on.length()) lightOn = (on == "1" || on == "true");
  if (lv.length()) lightLevel = constrain(lv.toInt(), 0, 100);
  applyLight();
  return sendJson(req, statusJson());
}

static esp_err_t setHandler(httpd_req_t *req) {
  sensor_t *s = esp_camera_sensor_get();
  String size = arg(req, "size"), q = arg(req, "quality");
  if (size == "svga") s->set_framesize(s, FRAMESIZE_SVGA);
  else if (size == "xga") s->set_framesize(s, FRAMESIZE_XGA);
  else if (size == "sxga") s->set_framesize(s, FRAMESIZE_SXGA);
  else if (size == "uxga") s->set_framesize(s, FRAMESIZE_UXGA);
  if (q.length()) s->set_quality(s, constrain(q.toInt(), 8, 30));
  return sendJson(req, statusJson());
}

#define BOUNDARY "printercamframe"
static esp_err_t streamHandler(httpd_req_t *req) {
  httpd_resp_set_type(req, "multipart/x-mixed-replace;boundary=" BOUNDARY);
  httpd_resp_set_hdr(req, "Cache-Control", "no-store");
  streamClients++;
  esp_err_t r = ESP_OK;
  char head[96];
  while (r == ESP_OK) {
    camera_fb_t *fb = esp_camera_fb_get();
    if (!fb) { r = ESP_FAIL; break; }
    int n = snprintf(head, sizeof(head),
                     "\r\n--" BOUNDARY "\r\nContent-Type: image/jpeg\r\nContent-Length: %u\r\n\r\n",
                     (unsigned)fb->len);
    r = httpd_resp_send_chunk(req, head, n);
    if (r == ESP_OK) r = httpd_resp_send_chunk(req, (const char *)fb->buf, fb->len);
    esp_camera_fb_return(fb);
  }
  streamClients--;
  return r;
}

static void startServers() {
  httpd_config_t cfg = HTTPD_DEFAULT_CONFIG();
  cfg.server_port = 80;
  cfg.ctrl_port = 32768;
  if (httpd_start(&webHttpd, &cfg) == ESP_OK) {
    httpd_uri_t u[] = {
      {"/", HTTP_GET, rootHandler, NULL},
      {"/status", HTTP_GET, statusHandler, NULL},
      {"/capture", HTTP_GET, captureHandler, NULL},
      {"/light", HTTP_GET, lightHandler, NULL},
      {"/set", HTTP_GET, setHandler, NULL},
    };
    for (auto &x : u) httpd_register_uri_handler(webHttpd, &x);
  }
  cfg.server_port = 81;
  cfg.ctrl_port = 32769;
  cfg.max_open_sockets = 3;
  if (httpd_start(&streamHttpd, &cfg) == ESP_OK) {
    httpd_uri_t s = {"/stream", HTTP_GET, streamHandler, NULL};
    httpd_register_uri_handler(streamHttpd, &s);
  }
}

void setup() {
  Serial.begin(115200);
  Serial.println("\nprintercam starting");
  pinMode(FLASH_LED_PIN, OUTPUT);
  digitalWrite(FLASH_LED_PIN, LOW);
  ring.begin();
  applyLight();  // off at boot

  if (!initCamera()) {
    delay(5000);
    ESP.restart();
  }

  WiFi.mode(WIFI_STA);
  WiFi.setHostname(HOSTNAME);
  WiFi.setSleep(false);  // no modem sleep: smoother stream
  WiFi.setAutoReconnect(true);
  WiFi.begin(WIFI_SSID, WIFI_PASSWORD);
  Serial.print("WiFi");
  for (int i = 0; i < 60 && WiFi.status() != WL_CONNECTED; i++) {
    delay(500);
    Serial.print(".");
  }
  if (WiFi.status() != WL_CONNECTED) {
    Serial.println("\nWIFI FAILED, restarting");
    ESP.restart();
  }
  Serial.printf("\nWIFI OK ip=%s rssi=%d\n", WiFi.localIP().toString().c_str(), WiFi.RSSI());

  MDNS.begin(HOSTNAME);
  ArduinoOTA.setHostname(HOSTNAME);
  ArduinoOTA.setPassword(OTA_PASSWORD);
  ArduinoOTA.begin();
  startServers();
  Serial.printf("READY http://%s/  stream http://%s:81/stream\n",
                WiFi.localIP().toString().c_str(), WiFi.localIP().toString().c_str());
}

void loop() {
  ArduinoOTA.handle();
  // If Wi-Fi stays lost for 2 minutes, restart (auto-reconnect sometimes sticks).
  if (WiFi.status() != WL_CONNECTED) {
    if (!wifiLostAt) wifiLostAt = millis();
    else if (millis() - wifiLostAt > 120000) ESP.restart();
  } else {
    wifiLostAt = 0;
  }
  static unsigned long lastLog = 0;
  if (millis() - lastLog > 30000) {
    lastLog = millis();
    Serial.printf("alive rssi=%d heap=%u clients=%d\n", WiFi.RSSI(), ESP.getFreeHeap(), streamClients);
  }
  delay(10);
}
