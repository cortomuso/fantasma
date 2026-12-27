# UpCloud attaches a database only to a network with a router.
resource "upcloud_router" "private" {
  name = local.name
}

resource "upcloud_network" "private" {
  name   = local.name
  zone   = local.zone
  router = upcloud_router.private.id

  ip_network {
    family             = "IPv4"
    address            = local.network
    dhcp               = true
    dhcp_default_route = false
  }
}
