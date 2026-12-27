locals {
  resolvers = ["94.237.127.9", "94.237.40.9"]
}

resource "upcloud_server" "fantasma" {
  hostname = local.name
  title    = local.name
  zone     = local.zone
  plan     = "STARTER-1xCPU-2GB"
  metadata = true

  firewall                                 = true
  firewall_private                         = true
  firewall_private_default_incoming_action = "drop"
  firewall_private_default_outgoing_action = "accept"

  template {
    storage = "Debian GNU/Linux 13 (Trixie)"
    size    = 20
    tier    = "standard"
  }

  network_interface {
    type = "public"
  }

  network_interface {
    type    = "private"
    network = upcloud_network.private.id
  }

  login {
    user              = "root"
    keys              = [var.ssh_key]
    create_password   = false
    password_delivery = "none"
  }

  # The network gives the route to the database only to servers that start after it.
  depends_on = [upcloud_managed_database_postgresql.fantasma]

  lifecycle {
    # Another key would replace the server.
    ignore_changes = [login]
  }
}

# This firewall is stateless. Replies to TCP connections of the server pass by themselves, those to UDP do not.
resource "upcloud_firewall_rules" "public" {
  server_id = upcloud_server.fantasma.id

  firewall_rule {
    comment                = "SSH"
    direction              = "in"
    action                 = "accept"
    family                 = "IPv4"
    protocol               = "tcp"
    destination_port_start = "22"
    destination_port_end   = "22"
  }

  dynamic "firewall_rule" {
    for_each = local.resolvers
    content {
      comment              = "Replies from DNS"
      direction            = "in"
      action               = "accept"
      family               = "IPv4"
      protocol             = "udp"
      source_address_start = firewall_rule.value
      source_address_end   = firewall_rule.value
      source_port_start    = "53"
      source_port_end      = "53"
    }
  }

  firewall_rule {
    comment           = "Replies from time servers"
    direction         = "in"
    action            = "accept"
    family            = "IPv4"
    protocol          = "udp"
    source_port_start = "123"
    source_port_end   = "123"
  }

  firewall_rule {
    direction = "in"
    action    = "drop"
  }
}

# The addresses of the load balancer can change, so the whole private network may enter. Nothing else is on it.
resource "upcloud_firewall_ruleset" "private" {
  name = local.name

  rules = [{
    comment                = "The two copies"
    direction              = "in"
    action                 = "accept"
    family                 = "IPv4"
    protocol               = "tcp"
    source_address_start   = cidrhost(local.network, 0)
    source_address_end     = cidrhost(local.network, -1)
    destination_port_start = 8080
    destination_port_end   = 8081
  }]
}

resource "upcloud_server_private_firewall_ruleset" "private" {
  server_id  = upcloud_server.fantasma.id
  ruleset_id = upcloud_firewall_ruleset.private.id
}
