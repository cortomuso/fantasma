resource "upcloud_managed_database_postgresql" "fantasma" {
  name  = local.name
  title = local.name
  zone  = local.zone

  plan_compute     = "rdb.development.1CPU-2GB"
  plan_storage_gib = 20
  plan_node_count  = 1
  plan_backups     = "mini"

  maintenance_window_dow  = "wednesday"
  maintenance_window_time = "03:00:00"

  termination_protection = local.prod

  network {
    name   = "private"
    type   = "private"
    family = "IPv4"
    uuid   = upcloud_network.private.id
  }

  properties {
    version       = "18"
    public_access = false
  }

  lifecycle {
    prevent_destroy = local.prod
  }
}
