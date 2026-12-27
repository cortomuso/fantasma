resource "upcloud_loadbalancer" "public" {
  name             = local.name
  plan             = "essentials"
  zone             = local.zone
  maintenance_dow  = "wednesday"
  maintenance_time = "03:00:00Z"

  networks {
    name   = "public"
    type   = "public"
    family = "IPv4"
  }

  networks {
    name    = "private"
    type    = "private"
    family  = "IPv4"
    network = upcloud_network.private.id
  }
}

resource "upcloud_loadbalancer_backend" "fantasma" {
  loadbalancer = upcloud_loadbalancer.public.id
  name         = "fantasma"

  # The deploy counts on these times.
  properties {
    health_check_type            = "http"
    health_check_url             = "/readyz"
    health_check_expected_status = 204
    health_check_interval        = 5
    health_check_fall            = 2
    health_check_rise            = 2
    timeout_server               = 15
  }
}

resource "upcloud_loadbalancer_static_backend_member" "copy" {
  for_each = toset(["8080", "8081"])

  backend      = upcloud_loadbalancer_backend.fantasma.id
  name         = "copy-${each.key}"
  ip           = upcloud_server.fantasma.network_interface[1].ip_address
  port         = tonumber(each.key)
  weight       = 100
  max_sessions = 50000
}

resource "upcloud_loadbalancer_dynamic_certificate_bundle" "public" {
  count = var.certificate ? 1 : 0

  name      = local.name
  hostnames = [var.hostname]
  key_type  = "ecdsa"
}

resource "upcloud_loadbalancer_frontend" "https" {
  count = var.certificate ? 1 : 0

  loadbalancer         = upcloud_loadbalancer.public.id
  name                 = "https"
  mode                 = "http"
  port                 = 443
  default_backend_name = upcloud_loadbalancer_backend.fantasma.name

  networks {
    name = "public"
  }
}

resource "upcloud_loadbalancer_frontend_rule" "forwarded" {
  count = var.certificate ? 1 : 0

  frontend = upcloud_loadbalancer_frontend.https[0].id
  name     = "forwarded-headers"
  priority = 100

  actions {
    set_forwarded_headers {
      active = true
    }
  }
}

resource "upcloud_loadbalancer_frontend_tls_config" "https" {
  count = var.certificate ? 1 : 0

  frontend           = upcloud_loadbalancer_frontend.https[0].id
  name               = "https"
  certificate_bundle = upcloud_loadbalancer_dynamic_certificate_bundle.public[0].id
}
