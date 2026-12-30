/*
 * The part of libusb that the CCID driver uses, with one device: the simulator
 * behind the Unix socket $SOLO_SIM_USB. See src/usb.rs for the protocol.
 */
#include <errno.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <unistd.h>
#include <pthread.h>

#include "libusb.h"

enum { OP_CONTROL, OP_BULK_OUT, OP_BULK_IN, PIPES };

struct pipe {
	int fd;
	pthread_mutex_t lock;
};

struct libusb_device {
	struct pipe pipes[PIPES];
};

/* The device outlives all handles, so a handle is just the device. */
static struct libusb_device device = {
	.pipes = {
		{ -1, PTHREAD_MUTEX_INITIALIZER },
		{ -1, PTHREAD_MUTEX_INITIALIZER },
		{ -1, PTHREAD_MUTEX_INITIALIZER },
	},
};

static int connect_pipe(void)
{
	struct sockaddr_un addr = { .sun_family = AF_UNIX };
	const char *path = getenv("SOLO_SIM_USB");
	if (path == NULL || strlen(path) >= sizeof(addr.sun_path))
		return -1;
	strcpy(addr.sun_path, path);
	int fd = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
	if (fd >= 0 && connect(fd, (struct sockaddr *)&addr, sizeof(addr)) < 0) {
		close(fd);
		fd = -1;
	}
	return fd;
}

static int transfer_all(int fd, void *data, size_t len, int out)
{
	char *p = data;
	while (len > 0) {
		ssize_t n = out ? send(fd, p, len, MSG_NOSIGNAL) : recv(fd, p, len, 0);
		if (n < 0 && errno == EINTR)
			continue;
		if (n <= 0)
			return -1;
		p += n;
		len -= n;
	}
	return 0;
}

/* Returns the number of bytes received or a libusb error. */
static int request(int op, uint8_t endpoint, unsigned int timeout, void *out, uint32_t out_len,
	void *in, uint32_t in_len)
{
	struct pipe *pipe = &device.pipes[op];
	int32_t status = LIBUSB_ERROR_NO_DEVICE;
	uint32_t len = 0;
	unsigned char header[10] = { op, endpoint };
	uint32_t request_len = op == OP_BULK_IN ? in_len : out_len;
	memcpy(header + 2, &timeout, 4);
	memcpy(header + 6, &request_len, 4);

	pthread_mutex_lock(&pipe->lock);
	if (pipe->fd < 0)
		pipe->fd = connect_pipe();
	if (pipe->fd < 0
		|| transfer_all(pipe->fd, header, sizeof(header), 1)
		|| transfer_all(pipe->fd, out, out_len, 1)
		|| transfer_all(pipe->fd, &status, 4, 0)
		|| transfer_all(pipe->fd, &len, 4, 0)
		|| (len <= in_len && transfer_all(pipe->fd, in, len, 0))) {
		status = LIBUSB_ERROR_NO_DEVICE;
	} else if (len > in_len) {
		status = LIBUSB_ERROR_OVERFLOW;
	}
	if (status == LIBUSB_ERROR_NO_DEVICE || status == LIBUSB_ERROR_OVERFLOW) {
		if (pipe->fd >= 0)
			close(pipe->fd);
		pipe->fd = -1;
	}
	pthread_mutex_unlock(&pipe->lock);
	return status ? status : (int)len;
}

static int get_descriptor(uint8_t type, uint8_t index, uint16_t lang, void *data, uint16_t len)
{
	return libusb_control_transfer(NULL, LIBUSB_ENDPOINT_IN, LIBUSB_REQUEST_GET_DESCRIPTOR,
		(type << 8) | index, lang, data, len, 1000);
}

int libusb_init(libusb_context **ctx)
{
	*ctx = NULL;
	return 0;
}

void libusb_exit(libusb_context *ctx)
{
	(void)ctx;
}

const char *libusb_error_name(int error)
{
	switch (error) {
	case 0: return "LIBUSB_SUCCESS";
	case LIBUSB_ERROR_IO: return "LIBUSB_ERROR_IO";
	case LIBUSB_ERROR_NO_DEVICE: return "LIBUSB_ERROR_NO_DEVICE";
	case LIBUSB_ERROR_TIMEOUT: return "LIBUSB_ERROR_TIMEOUT";
	case LIBUSB_ERROR_OVERFLOW: return "LIBUSB_ERROR_OVERFLOW";
	case LIBUSB_ERROR_PIPE: return "LIBUSB_ERROR_PIPE";
	default: return "LIBUSB_ERROR_OTHER";
	}
}

ssize_t libusb_get_device_list(libusb_context *ctx, libusb_device ***list)
{
	(void)ctx;
	struct libusb_device_descriptor desc;
	*list = calloc(2, sizeof(**list));
	if (*list == NULL)
		return LIBUSB_ERROR_NO_MEM;
	if (libusb_get_device_descriptor(&device, &desc) < 0)
		return 0;
	(*list)[0] = &device;
	return 1;
}

void libusb_free_device_list(libusb_device **list, int unref)
{
	(void)unref;
	free(list);
}

int libusb_get_device_descriptor(libusb_device *dev, struct libusb_device_descriptor *desc)
{
	(void)dev;
	int n = get_descriptor(LIBUSB_DT_DEVICE, 0, 0, desc, LIBUSB_DT_DEVICE_SIZE);
	return n == LIBUSB_DT_DEVICE_SIZE ? 0 : n < 0 ? n : LIBUSB_ERROR_IO;
}

#define MAX_INTERFACES 4

/* Everything libusb_get_active_config_descriptor() returns, in one allocation. */
struct config {
	struct libusb_config_descriptor config;
	struct libusb_interface interfaces[MAX_INTERFACES];
	struct libusb_interface_descriptor alts[MAX_INTERFACES];
	struct libusb_endpoint_descriptor endpoints[MAX_INTERFACES][4];
	unsigned char raw[512];
};

/* Handles interfaces with a single alternate setting. */
int libusb_get_active_config_descriptor(libusb_device *dev, struct libusb_config_descriptor **out)
{
	(void)dev;
	struct config *c = calloc(1, sizeof(*c));
	if (c == NULL)
		return LIBUSB_ERROR_NO_MEM;
	int n = get_descriptor(LIBUSB_DT_CONFIG, 0, 0, c->raw, sizeof(c->raw));
	if (n < LIBUSB_DT_CONFIG_SIZE)
		goto error;
	memcpy(&c->config, c->raw, LIBUSB_DT_CONFIG_SIZE);
	if (c->config.wTotalLength != n || c->config.bNumInterfaces > MAX_INTERFACES)
		goto error;
	c->config.interface = c->interfaces;

	struct libusb_interface_descriptor *alt = NULL;
	int interfaces = 0, endpoints = 0;
	for (int i = c->raw[0]; i < n; i += c->raw[i]) {
		const unsigned char *p = c->raw + i;
		if (i + 2 > n || p[0] < 2 || i + p[0] > n)
			goto error;
		if (p[1] == LIBUSB_DT_INTERFACE && p[0] == LIBUSB_DT_INTERFACE_SIZE) {
			if (interfaces == c->config.bNumInterfaces
				|| (alt && endpoints != alt->bNumEndpoints))
				goto error;
			alt = &c->alts[interfaces];
			memcpy(alt, p, LIBUSB_DT_INTERFACE_SIZE);
			alt->endpoint = c->endpoints[interfaces];
			c->interfaces[interfaces].altsetting = alt;
			c->interfaces[interfaces++].num_altsetting = 1;
			endpoints = 0;
		} else if (p[1] == LIBUSB_DT_ENDPOINT && p[0] == LIBUSB_DT_ENDPOINT_SIZE) {
			if (alt == NULL || endpoints == 4)
				goto error;
			memcpy(&c->endpoints[interfaces - 1][endpoints++], p, LIBUSB_DT_ENDPOINT_SIZE);
		} else if (alt && endpoints == 0) {
			/* class descriptor of the interface */
			if (alt->extra == NULL)
				alt->extra = p;
			alt->extra_length += p[0];
		}
	}
	if (interfaces != c->config.bNumInterfaces || endpoints != alt->bNumEndpoints)
		goto error;
	*out = &c->config;
	return 0;
error:
	free(c);
	return n < 0 ? n : LIBUSB_ERROR_IO;
}

void libusb_free_config_descriptor(struct libusb_config_descriptor *config)
{
	free(config);
}

int libusb_get_string_descriptor_ascii(libusb_device_handle *handle, uint8_t index,
	unsigned char *data, int length)
{
	(void)handle;
	unsigned char raw[255];
	int n = get_descriptor(LIBUSB_DT_STRING, index, 0x0409, raw, sizeof(raw));
	if (n < 0)
		return n;
	int len = 0;
	for (int i = 2; i + 1 < n && len + 1 < length; i += 2)
		data[len++] = raw[i + 1] || raw[i] > 0x7f ? '?' : raw[i];
	data[len] = 0;
	return len;
}

uint8_t libusb_get_bus_number(libusb_device *dev)
{
	(void)dev;
	return 1;
}

uint8_t libusb_get_device_address(libusb_device *dev)
{
	(void)dev;
	return 1;
}

int libusb_get_port_numbers(libusb_device *dev, uint8_t *ports, int len)
{
	(void)dev;
	if (len < 1)
		return LIBUSB_ERROR_OVERFLOW;
	ports[0] = 1;
	return 1;
}

int libusb_open(libusb_device *dev, libusb_device_handle **handle)
{
	*handle = (libusb_device_handle *)dev;
	return 0;
}

void libusb_close(libusb_device_handle *handle)
{
	(void)handle;
	for (int i = 0; i < PIPES; i++) {
		pthread_mutex_lock(&device.pipes[i].lock);
		if (device.pipes[i].fd >= 0)
			close(device.pipes[i].fd);
		device.pipes[i].fd = -1;
		pthread_mutex_unlock(&device.pipes[i].lock);
	}
}

libusb_device *libusb_get_device(libusb_device_handle *handle)
{
	return (libusb_device *)handle;
}

int libusb_set_configuration(libusb_device_handle *handle, int configuration)
{
	(void)handle;
	(void)configuration;
	return 0;
}

int libusb_claim_interface(libusb_device_handle *handle, int interface)
{
	(void)handle;
	(void)interface;
	return 0;
}

int libusb_release_interface(libusb_device_handle *handle, int interface)
{
	(void)handle;
	(void)interface;
	return 0;
}

int libusb_control_transfer(libusb_device_handle *handle, uint8_t type, uint8_t req,
	uint16_t value, uint16_t index, unsigned char *data, uint16_t len, unsigned int timeout)
{
	(void)handle;
	unsigned char setup[8] = { type, req, value, value >> 8, index, index >> 8, len, len >> 8 };
	if (!(type & LIBUSB_ENDPOINT_IN) && len)
		return LIBUSB_ERROR_NOT_SUPPORTED;
	return request(OP_CONTROL, 0, timeout, setup, sizeof(setup), data, len);
}

int libusb_bulk_transfer(libusb_device_handle *handle, unsigned char endpoint,
	unsigned char *data, int length, int *transferred, unsigned int timeout)
{
	(void)handle;
	int in = endpoint & LIBUSB_ENDPOINT_IN;
	int n = in ? request(OP_BULK_IN, endpoint, timeout, NULL, 0, data, length)
		: request(OP_BULK_OUT, endpoint, timeout, data, length, NULL, 0);
	*transferred = n < 0 ? 0 : in ? n : length;
	return n < 0 ? n : 0;
}

/*
 * The device has no interrupt endpoint. Linux rejects a transfer to a missing
 * endpoint on submission, which libusb reports as an I/O error.
 */
int libusb_interrupt_transfer(libusb_device_handle *handle, unsigned char endpoint,
	unsigned char *data, int length, int *transferred, unsigned int timeout)
{
	(void)handle;
	(void)endpoint;
	(void)data;
	(void)length;
	(void)timeout;
	*transferred = 0;
	return LIBUSB_ERROR_IO;
}

struct libusb_transfer *libusb_alloc_transfer(int iso_packets)
{
	(void)iso_packets;
	return calloc(1, sizeof(struct libusb_transfer));
}

int libusb_submit_transfer(struct libusb_transfer *transfer)
{
	(void)transfer;
	return LIBUSB_ERROR_IO;
}

int libusb_cancel_transfer(struct libusb_transfer *transfer)
{
	(void)transfer;
	return LIBUSB_ERROR_NOT_FOUND;
}

void libusb_free_transfer(struct libusb_transfer *transfer)
{
	free(transfer);
}

int libusb_handle_events_completed(libusb_context *ctx, int *completed)
{
	(void)ctx;
	*completed = 1;
	return 0;
}
